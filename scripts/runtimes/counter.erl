-module(counter).
-export([memory/0, http/0]).

memory() ->
    Pids = [spawn_link(fun() -> counter(0) end) || _ <- lists:seq(1, 100000)],
    io:format("~p~n", [length(Pids)]),
    receive after 10000 -> lists:foreach(fun(Pid) -> exit(Pid, kill) end, Pids) end.

counter(Count) ->
    receive
        {From, Delta} ->
            Next = Count + Delta,
            From ! {self(), Next},
            counter(Next)
    end.

http() ->
    {ok, Listener} = gen_tcp:listen(0, [binary, {ip, {127,0,0,1}}, {active, false},
                                       {packet, http_bin}, {nodelay, true}]),
    {ok, Port} = inet:port(Listener),
    io:format("{\"listening\":\"http://127.0.0.1:~p\"}~n", [Port]),
    accept(Listener, spawn_link(fun() -> counter(0) end)).

accept(Listener, Counter) ->
    {ok, Socket} = gen_tcp:accept(Listener),
    Worker = spawn(fun() -> receive go -> request(Socket, Counter) end end),
    ok = gen_tcp:controlling_process(Socket, Worker),
    Worker ! go,
    accept(Listener, Counter).

request(Socket, Counter) ->
    case gen_tcp:recv(Socket, 0, 5000) of
        {ok, {http_request, 'POST', {abs_path, <<"/inc">>}, {1, 1}}} ->
            Size = headers(Socket, undefined),
            ok = inet:setopts(Socket, [{packet, raw}]),
            {ok, Body} = gen_tcp:recv(Socket, Size, 5000),
            [Delta] = json:decode(Body),
            Counter ! {self(), Delta},
            Reply = receive {Counter, Value} -> json:encode(#{reply => Value}) end,
            ok = gen_tcp:send(Socket, ["HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ",
                                       integer_to_binary(iolist_size(Reply)), "\r\n\r\n", Reply]),
            ok = inet:setopts(Socket, [{packet, http_bin}]),
            request(Socket, Counter);
        _ -> gen_tcp:close(Socket)
    end.

headers(Socket, Size) ->
    case gen_tcp:recv(Socket, 0, 5000) of
        {ok, {http_header, _, 'Content-Length', _, Length}} -> headers(Socket, binary_to_integer(Length));
        {ok, {http_header, _, _, _, _}} -> headers(Socket, Size);
        {ok, http_eoh} when Size > 0, Size =< 1024 -> Size
    end.
