use super::reactor::{
    PendingResponse, REACTOR_READ_CHUNK, REACTOR_WRITE_COALESCE_BYTES, ReactorBuffers, ReactorConn,
};
use super::rpc::{
    RpcEnv, RpcMethod, RpcPayload, RpcSubmission, RpcTarget, finish_rpc_outcome, submit_rpc,
};
use super::*;

impl PendingResponse {
    pub(super) fn finish(
        &mut self,
        env: &DispatchEnv<'_>,
        outcome: Result<RequestOutcome, wings_runtime::RuntimeError>,
        conn: &mut ReactorConn,
        bufs: &mut ReactorBuffers,
        now: Instant,
    ) -> Result<bool, RpcError> {
        let result = outcome.map_err(RpcError::from_dispatch_error);
        bufs.out.clear();
        if let Some(route) = self.route.take() {
            if self.request.reply_type() == ValueType::Pid {
                let next = result.and_then(|outcome| {
                    let entry = env.entry.ok_or(RpcError::HandlerFailed)?;
                    route.forward(env, outcome, entry, conn, bufs, now)
                });
                conn.advance_read(route.body_len, now);
                self.request = next?;
                return Ok(false);
            }
            conn.advance_read(route.body_len, now);
        }
        finish_rpc_outcome(
            env.adapter,
            Some(self.request.reply_type()),
            result?,
            &mut bufs.out,
        )?;
        Ok(true)
    }
}

pub(super) fn dispatch_tcp_frame(
    env: &DispatchEnv<'_>,
    conn: &mut ReactorConn,
    bufs: &mut ReactorBuffers,
    local: Option<&mut wings_runtime::LocalWorker>,
    now: Instant,
) -> bool {
    let unconsumed = &conn.read_buf[conn.read_offset()..];
    let Some(newline_rel) = unconsumed.iter().position(|&b| b == b'\n') else {
        if unconsumed.len() > MAX_LINE_BYTES {
            conn.queue_rpc_error(
                ServeProtocol::TCP,
                &RpcError::BadRequest("request exceeds size limit".into()),
                true,
                &mut bufs.out,
                now,
            );
        }
        return true;
    };
    let frame_len = newline_rel + 1;
    if frame_len > MAX_LINE_BYTES {
        conn.queue_rpc_error(
            ServeProtocol::TCP,
            &RpcError::BadRequest("request exceeds size limit".into()),
            true,
            &mut bufs.out,
            now,
        );
        return true;
    }
    let trimmed = unconsumed[..frame_len].trim_ascii();
    if trimmed.is_empty() {
        conn.advance_read(frame_len, now);
        return true;
    }
    bufs.out.clear();
    let outcome = match bufs.json.parse_envelope(trimmed) {
        Err(err) => Err(RpcError::BadRequest(err)),
        Ok((view, msg_name, args)) => match env.entry {
            None => Err(RpcError::UnknownHandler(msg_name.to_string())),
            Some(entry) => {
                let rpc_env = RpcEnv {
                    account: &conn.account,
                    adapter: env.adapter,
                    module: entry.module,
                    allowlist: entry.allowlist,
                    handle: env.handle,
                    max_steps: env.max_steps,
                    max_arg_bytes: MAX_LINE_BYTES,
                };
                submit_rpc(
                    &rpc_env,
                    RpcTarget::Entry(entry),
                    RpcMethod::Named(msg_name),
                    RpcPayload {
                        view,
                        raw_args: args,
                    },
                    &mut bufs.byte_args,
                    &mut bufs.out,
                    local,
                )
            }
        },
    };
    conn.advance_read(frame_len, now);
    match outcome {
        Ok(RpcSubmission::Immediate) => conn.queue_bytes(&[], &bufs.out),
        Ok(RpcSubmission::Pending(request)) => {
            conn.pending = Some(PendingResponse {
                request,
                http_close: false,
                route: None,
            });
        }
        Err(err) => conn.queue_rpc_error(ServeProtocol::TCP, &err, false, &mut bufs.out, now),
    }
    true
}

fn reject_http_header_request(
    conn: &mut ReactorConn,
    bufs: &mut ReactorBuffers,
    error: http::HeadError,
    now: Instant,
) {
    let (status, reason, message) = match error {
        http::HeadError::BadRequest(msg) => (400, "Bad Request", msg),
        http::HeadError::Forbidden(msg) => (403, "Forbidden", msg),
        http::HeadError::UnsupportedMediaType(msg) => (415, "Unsupported Media Type", msg),
    };
    bufs.out.clear();
    let _ = serde_json::to_writer(&mut bufs.out, &ErrorResponse { error: message });
    bufs.out.push(b'\n');
    conn.queue_http_json(status, reason, &bufs.out, true, now);
}

pub(super) fn dispatch_http_frame(
    env: &DispatchEnv<'_>,
    conn: &mut ReactorConn,
    bufs: &mut ReactorBuffers,
    mut local: Option<&mut wings_runtime::LocalWorker>,
    now: Instant,
) -> bool {
    let entry = env.entry;
    let handle = env.handle;
    let unconsumed = &conn.read_buf[conn.read_offset()..];
    let address = *conn
        .local_addr
        .get_or_init(|| conn.stream.local_addr().ok());
    let http::RequestHead {
        method,
        path,
        header_end,
        body_len,
        close_conn,
        ..
    } = match http::parse_request_head_with_limit(
        unconsumed,
        address,
        &mut bufs.post_head,
        env.http_max_body_bytes,
    ) {
        Ok(Some(head)) => head,
        Ok(None) => return true,
        Err(err) => {
            reject_http_header_request(conn, bufs, err, now);
            return true;
        }
    };
    let is_get = method == "GET";
    let is_post = method == "POST";

    let total_len = header_end + body_len;
    if unconsumed.len() < total_len {
        return true;
    }

    if is_get && path == "/readyz" {
        conn.advance_read(total_len, now);
        if !handle.is_draining() && entry.is_some_and(|entry| entry.ready(handle)) {
            conn.queue_http_json(200, "OK", b"{\"ready\":true}\n", close_conn, now);
        } else {
            conn.queue_http_json(
                503,
                "Service Unavailable",
                b"{\"ready\":false}\n",
                close_conn,
                now,
            );
        }
        return true;
    }
    if is_get && path == "/healthz" {
        conn.advance_read(total_len, now);
        if handle.is_draining() {
            conn.queue_http_json(
                503,
                "Service Unavailable",
                b"{\"ok\":false,\"draining\":true}\n",
                close_conn,
                now,
            );
        } else {
            conn.queue_http_json(200, "OK", b"{\"ok\":true}\n", close_conn, now);
        }
        return true;
    }
    if !is_post {
        conn.advance_read(total_len, now);
        conn.queue_http_json(
            404,
            "Not Found",
            b"{\"error\":\"not_found\"}\n",
            close_conn,
            now,
        );
        return true;
    }

    if let Some(entry) = entry
        && let Some(route) = entry.route
    {
        match route.start(
            env,
            entry,
            conn,
            http_route::HttpRouteRequest {
                path,
                body: &unconsumed[header_end..total_len],
                http_close: close_conn,
                now,
            },
            bufs,
            local.as_deref_mut(),
        ) {
            Ok(http_route::RouteStart::Immediate) => {
                conn.advance_read(total_len, now);
                conn.queue_http_json_bounded(
                    200,
                    "OK",
                    &bufs.out,
                    env.http_max_response_bytes,
                    close_conn,
                    now,
                );
                return true;
            }
            Ok(http_route::RouteStart::Pending {
                response,
                consume_body,
            }) => {
                conn.advance_read(if consume_body { total_len } else { header_end }, now);
                conn.pending = Some(response);
                return true;
            }
            Err(err) => {
                conn.advance_read(total_len, now);
                conn.queue_rpc_error(ServeProtocol::HTTP, &err, close_conn, &mut bufs.out, now);
                return true;
            }
            Ok(http_route::RouteStart::NotMatched) => {}
        }
    }
    let body = &unconsumed[header_end..total_len];
    enum PostResult {
        NotFound,
        BadRoute(String),
        Submitted(Result<RpcSubmission, RpcError>),
    }
    bufs.out.clear();
    let post_res = match bufs.json.parse_http_route(path, body) {
        Err(RouteError::NotFound) => PostResult::NotFound,
        Err(RouteError::BadRequest(err)) => PostResult::BadRoute(err),
        Ok((view, msg_name, args)) => match entry {
            None => PostResult::Submitted(Err(RpcError::UnknownHandler(msg_name.to_string()))),
            Some(entry)
                if entry
                    .route
                    .is_some_and(|route| route.lookup.schema().name == msg_name) =>
            {
                PostResult::NotFound
            }
            Some(entry) => {
                let rpc_env = RpcEnv {
                    account: &conn.account,
                    adapter: env.adapter,
                    module: entry.module,
                    allowlist: entry.allowlist,
                    handle,
                    max_steps: env.max_steps,
                    max_arg_bytes: env.http_max_body_bytes,
                };
                let payload = RpcPayload {
                    view,
                    raw_args: args,
                };
                let cached_id = {
                    let module_ptr = std::ptr::from_ref(entry.module.manifest()) as usize;
                    let name_bytes = msg_name.as_bytes();
                    if let Some(ref cached) = bufs.cached_handler
                        && cached.module_ptr == module_ptr
                        && cached.len == name_bytes.len()
                        && &cached.name[..cached.len] == name_bytes
                    {
                        Ok(&cached.id)
                    } else {
                        Err(())
                    }
                };
                match cached_id {
                    Ok(handler) => PostResult::Submitted(submit_rpc(
                        &rpc_env,
                        RpcTarget::Entry(entry),
                        RpcMethod::Cached(handler),
                        payload,
                        &mut bufs.byte_args,
                        &mut bufs.out,
                        local,
                    )),
                    Err(()) => {
                        let name_owned = msg_name.to_string();
                        let res = submit_rpc(
                            &rpc_env,
                            RpcTarget::Entry(entry),
                            RpcMethod::Named(msg_name),
                            payload,
                            &mut bufs.byte_args,
                            &mut bufs.out,
                            local,
                        );
                        if res.is_ok() {
                            let _ =
                                bufs.resolve_handler(entry.module, &name_owned, entry.allowlist);
                        }
                        PostResult::Submitted(res)
                    }
                }
            }
        },
    };
    conn.advance_read(total_len, now);

    match post_res {
        PostResult::NotFound => {
            conn.queue_http_json(
                404,
                "Not Found",
                b"{\"error\":\"not_found\"}\n",
                close_conn,
                now,
            );
        }
        PostResult::BadRoute(err) => {
            bufs.out.clear();
            let _ = serde_json::to_writer(&mut bufs.out, &ErrorResponse { error: &err });
            bufs.out.push(b'\n');
            conn.queue_http_json(400, "Bad Request", &bufs.out, close_conn, now);
        }
        PostResult::Submitted(Ok(RpcSubmission::Immediate)) => {
            conn.queue_http_json_bounded(
                200,
                "OK",
                &bufs.out,
                env.http_max_response_bytes,
                close_conn,
                now,
            );
        }
        PostResult::Submitted(Ok(RpcSubmission::Pending(request))) => {
            conn.pending = Some(PendingResponse {
                request,
                http_close: close_conn,
                route: None,
            });
        }
        PostResult::Submitted(Err(err)) => {
            conn.queue_rpc_error(ServeProtocol::HTTP, &err, close_conn, &mut bufs.out, now);
        }
    }
    true
}

pub(super) fn drain_buffered_frames(
    env: &DispatchEnv<'_>,
    conn: &mut ReactorConn,
    bufs: &mut ReactorBuffers,
    mut local: Option<&mut wings_runtime::LocalWorker>,
    now: Instant,
) -> bool {
    while conn.pending.is_none()
        && !conn.close_after_write()
        && conn.pending_write_len() < REACTOR_WRITE_COALESCE_BYTES
    {
        let before = conn.unconsumed_len();
        if before == 0 {
            break;
        }
        let ok = (env.protocol.dispatch)(env, conn, bufs, local.as_deref_mut(), now);
        if !ok || (conn.close_after_write() && !conn.has_write_pending()) {
            return false;
        }
        if conn.pending_write_len() >= REACTOR_WRITE_COALESCE_BYTES && !conn.flush_write(now) {
            return false;
        }
        if conn.unconsumed_len() == before {
            break;
        }
    }
    conn.compact_read_buf();
    true
}

pub(super) fn handle_readable(
    env: &DispatchEnv<'_>,
    conn: &mut ReactorConn,
    read_tmp: &mut [u8; REACTOR_READ_CHUNK],
    bufs: &mut ReactorBuffers,
    local: Option<&mut wings_runtime::LocalWorker>,
    now: Instant,
) -> bool {
    let max_read_buffer = if env.protocol.http {
        (MAX_HTTP_HEADERS_BYTES + env.http_max_body_bytes)
            .max((MAX_HTTP_HEADERS_BYTES + MAX_HTTP_BODY_BYTES) * 2)
    } else {
        MAX_LINE_BYTES * 2
    };
    loop {
        if conn.unconsumed_len() >= max_read_buffer {
            break;
        }
        let available = read_tmp.len().min(max_read_buffer - conn.unconsumed_len());
        match conn.stream.read(&mut read_tmp[..available]) {
            Ok(0) => {
                conn.set_eof_seen(true);
                break;
            }
            Ok(n) => {
                conn.last_activity = now;
                if !conn.append_input(&read_tmp[..n], max_read_buffer) {
                    return false;
                }
                if n < read_tmp.len() {
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    if !drain_buffered_frames(env, conn, bufs, local, now) {
        return false;
    }
    if conn.has_unconsumed_read() && !conn.has_frame_started() {
        conn.set_frame_started_at(Some(conn.last_activity));
    }
    !(conn.eof_seen() && conn.pending.is_none() && !conn.has_write_pending())
}
