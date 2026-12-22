/* Pushover recorder for the UI suite.
 *
 * Curlew is configured to deliver to http://127.0.0.1:19096/1/messages.json.
 * POSTs are stored in memory; GET /received returns them as JSON so the
 * suite can assert that a page actually went out. */
'use strict';

const http = require('http');

const PORT = Number(process.env.PUSH_PORT || 19096);
const received = [];

const server = http.createServer((req, res) => {
  if (req.method === 'POST') {
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      received.push({ at: Date.now(), url: req.url, body });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"status":1,"id":"recorder"}');
    });
    return;
  }
  if (req.method === 'GET' && req.url === '/received') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify(received));
    return;
  }
  res.writeHead(404);
  res.end();
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(`pushover recorder on 127.0.0.1:${PORT}`);
});
