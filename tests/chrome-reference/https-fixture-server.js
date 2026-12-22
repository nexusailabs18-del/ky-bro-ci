#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M5 HTTPS fixture server — serves the same fixture
// tree as fixture-server.js over TLS with ALPN `h2` + `http/1.1`, so Chrome
// negotiates HTTP/2 and emits a capturable H2 connection fingerprint.
//
// A self-signed cert is used so the capture is deterministic and permanent
// (no external network dependency). Chrome must be launched with
// --ignore-certificate-errors; KYVELIX with --accept-insecure-certs.
//
// Usage:
//   node tests/chrome-reference/https-fixture-server.js [--port 9501]
//
// Verify negotiation:
//   curl -sk --http2 -o /dev/null -w "%{http_version}\n" https://127.0.0.1:9501/chrome-ref/h2-probe.html

'use strict';

const fs = require('fs');
const path = require('path');
const http2 = require('http2');
const http = require('http');
const url = require('url');

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}

const PORT = parseInt(argValue('--port', process.env.KYVELIX_CHROMEREF_TLS_PORT || '9501'), 10);
const CERT = path.join(__dirname, 'fixtures', 'tls', 'cert.pem');
const KEY = path.join(__dirname, 'fixtures', 'tls', 'key.pem');

const PIXEL_PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8AAAwAB/AL+cwAAAABJRU5ErkJggg==',
  'base64'
);

const HTML = (body, title) =>
  `<!DOCTYPE html>\n<html>\n<head>\n<meta charset="utf-8">\n<title>${title}</title>\n</head>\n<body>\n${body}\n</body>\n</html>\n`;

const ROUTES = {
  '/chrome-ref/h2-probe.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<h1 id="t">h2-probe</h1>',
        '<link rel="stylesheet" href="/chrome-ref/style.css">',
        '<img src="/chrome-ref/pixel.png" alt="px" width="1" height="1">',
        '<script src="/chrome-ref/app.js"></script>',
      ].join('\n'),
      'h2-probe'
    ),
  }),
  '/chrome-ref/style.css': () => ({ type: 'text/css', body: 'body{color:#333}\n#t{font-weight:bold}\n' }),
  '/chrome-ref/app.js': () => ({ type: 'application/javascript; charset=utf-8', body: 'window.__kyref = { loaded: true };\n' }),
  '/chrome-ref/pixel.png': () => ({ type: 'image/png', body: PIXEL_PNG }),
  '/chrome-ref/api/data.json': () => ({
    type: 'application/json; charset=utf-8',
    body: JSON.stringify({ ok: true, n: 1, src: 'chrome-ref-tls' }),
  }),
};

function respond(res, status, type, body) {
  const isBuf = Buffer.isBuffer(body);
  const headers = {
    'content-type': type,
    'content-length': isBuf ? body.length : Buffer.byteLength(body),
  };
  if (res.stream && res.stream.respond) {
    // http2 compatibility response
    res.stream.respond({ ':status': status, ...headers });
  } else {
    res.writeHead(status, headers);
  }
  res.end(body);
}

function routeFor(pathname) {
  if (ROUTES[pathname]) {
    const r = ROUTES[pathname]();
    return [200, r.type, r.body];
  }
  return [404, 'text/html; charset=utf-8', HTML('<h1>404</h1>', '404')];
}

const server = http2.createSecureServer(
  {
    cert: fs.readFileSync(CERT),
    key: fs.readFileSync(KEY),
    ALPNProtocols: ['h2', 'http/1.1'],
    allowHTTP1: true,
  },
  (req, res) => {
    const parsed = url.parse(req.url, true);
    const [status, type, body] = routeFor(parsed.pathname);
    respond(res, status, type, body);
  }
);

server.on('session', (session) => {
  process.stdout.write(
    `[tls-fixture] h2 session opened (alpn=${session.socket.alpnProtocol}) streams=${Object.keys(session.state.streams || {}).length}\n`
  );
});
server.on('session', (s) => s.on('close', () => process.stdout.write('[tls-fixture] h2 session closed\n')));
server.on('unknownProtocol', (socket) => {
  // http/1.1 fallback (allowHTTP1 handles it via 'request')
});

server.listen(PORT, '127.0.0.1', () => {
  process.stdout.write(`chrome-ref TLS fixture server listening on https://127.0.0.1:${PORT} (ALPN h2+http/1.1)\n`);
});
