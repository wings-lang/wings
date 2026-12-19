if (process.argv[2] === 'memory') {
  globalThis.counters = Array.from({ length: 100_000 }, () => ({ count: 0 }));
  console.log(globalThis.counters.length);
  setTimeout(() => process.exit(1), 10_000);
} else {
  let count = 0;
  const ready = port => console.log(JSON.stringify({ listening: `http://127.0.0.1:${port}` }));
  if (globalThis.Bun) {
    const server = Bun.serve({
      hostname: '127.0.0.1', port: 0,
      async fetch(request) {
        const [delta] = await request.json();
        count += delta;
        return Response.json({ reply: count });
      },
    });
    ready(server.port);
  } else {
    const { createServer } = await import('node:http');
    const server = createServer((request, response) => {
      let body = '';
      request.on('data', chunk => { body += chunk; });
      request.on('end', () => {
        const [delta] = JSON.parse(body);
        count += delta;
        response.setHeader('Content-Type', 'application/json');
        response.end(JSON.stringify({ reply: count }));
      });
    });
    server.listen(0, '127.0.0.1', () => ready(server.address().port));
  }
}
