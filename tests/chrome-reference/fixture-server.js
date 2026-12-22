#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: permanent fixture server for the Chrome-reference
// capture matrix (M4/M5/M6 gate work).
//
// Why Node and not `kyvelix-wpt`: the WptServer lives inside the WPT runner
// process (crates/testkit/src/wpt_server.rs) and shuts down when the runner
// exits, so it cannot serve a long-lived reference capture. This server is a
// standalone, dependency-free static file server with the exact behaviours the
// M4 matrix needs (redirect chains, POST echo, iframe/subresource trees,
// data: URLs) so the SAME matrix can be replayed against real Chrome-for-
// Testing 131 and against the KYVELIX engine byte-for-byte.
//
// Usage:
//   node tests/chrome-reference/fixture-server.js [--port 9500] [--root DIR]
//
// Routes (all under /chrome-ref/):
//   /chrome-ref/simple.html            simple HTML page
//   /chrome-ref/subresources.html      css + js + img + favicon subresources
//   /chrome-ref/redirect-start.html    302 -> /chrome-ref/redirect-mid.html
//   /chrome-ref/redirect-mid.html      302 -> /chrome-ref/redirect-end.html
//   /chrome-ref/redirect-end.html      200 final page
//   /chrome-ref/xhr.html               page that issues an XHR on load
//   /chrome-ref/fetch.html             page that issues fetch() on load
//   /chrome-ref/iframe.html            page with a same-origin iframe
//   /chrome-ref/iframe-child.html      iframe target
//   /chrome-ref/data-url.html          page that navigates to a data: URL
//   /chrome-ref/post-form.html         page with a POST form
//   /chrome-ref/echo                   POST echo endpoint (form target)
//   /chrome-ref/api/data.json          JSON endpoint (XHR/fetch target)
//   /chrome-ref/style.css              subresource
//   /chrome-ref/app.js                 subresource
//   /chrome-ref/pixel.png              1x1 PNG subresource
//   /chrome-ref/404.html              missing resource (loadingFailed case)
//   /chrome-ref/h2-probe.html         page used for the M5 H2 capture

'use strict';

const http = require('http');
const fs = require('fs');
const path = require('path');
const url = require('url');

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}

const PORT = parseInt(argValue('--port', process.env.KYVELIX_CHROMEREF_PORT || '9500'), 10);
const ROOT = path.resolve(argValue('--root', path.join(__dirname, 'fixtures')));

// A deterministic 1x1 transparent PNG (no binary fixture file needed).
const PIXEL_PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8AAAwAB/AL+cwAAAABJRU5ErkJggg==',
  'base64'
);

const HTML = (body, title) =>
  `<!DOCTYPE html>\n<html>\n<head>\n<meta charset="utf-8">\n<title>${title}</title>\n</head>\n<body>\n${body}\n</body>\n</html>\n`;

const ROUTES = {
  '/chrome-ref/simple.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML('<h1 id="t">simple</h1><p>kyvelix chrome-reference fixture</p>', 'simple'),
  }),
  '/chrome-ref/subresources.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<link rel="stylesheet" href="/chrome-ref/style.css">',
        '<script src="/chrome-ref/app.js"></script>',
        '<img src="/chrome-ref/pixel.png" alt="px" width="1" height="1">',
        '<link rel="icon" href="/chrome-ref/pixel.png">',
        '<h1 id="t">subresources</h1>',
      ].join('\n'),
      'subresources'
    ),
  }),
  '/chrome-ref/style.css': () => ({
    type: 'text/css',
    body: 'body{color:#333;background:#fff}\n#t{font-weight:bold}\n',
  }),
  '/chrome-ref/app.js': () => ({
    type: 'application/javascript; charset=utf-8',
    body: 'window.__kyref = { loaded: true, n: 1 };\n',
  }),
  '/chrome-ref/pixel.png': () => ({ type: 'image/png', body: PIXEL_PNG }),
  '/chrome-ref/redirect-start.html': () => ({
    type: 'text/html; charset=utf-8',
    status: 302,
    headers: { Location: '/chrome-ref/redirect-mid.html' },
    body: HTML('<p>redirecting</p>', 'redirect-start'),
  }),
  '/chrome-ref/redirect-mid.html': () => ({
    type: 'text/html; charset=utf-8',
    status: 302,
    headers: { Location: '/chrome-ref/redirect-end.html' },
    body: HTML('<p>redirecting</p>', 'redirect-mid'),
  }),
  '/chrome-ref/redirect-end.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML('<h1 id="t">redirect-end</h1>', 'redirect-end'),
  }),
  '/chrome-ref/xhr.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<h1 id="t">xhr</h1>',
        '<script>',
        'var x = new XMLHttpRequest();',
        'x.open("GET", "/chrome-ref/api/data.json", true);',
        'x.onload = function(){ window.__kyref_xhr = x.responseText; };',
        'x.send();',
        '</script>',
      ].join('\n'),
      'xhr'
    ),
  }),
  '/chrome-ref/fetch.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<h1 id="t">fetch</h1>',
        '<script>',
        'fetch("/chrome-ref/api/data.json").then(function(r){ return r.text(); })',
        '  .then(function(t){ window.__kyref_fetch = t; });',
        '</script>',
      ].join('\n'),
      'fetch'
    ),
  }),
  '/chrome-ref/iframe.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<h1 id="t">iframe</h1>',
        '<iframe src="/chrome-ref/iframe-child.html" width="200" height="100"></iframe>',
      ].join('\n'),
      'iframe'
    ),
  }),
  '/chrome-ref/iframe-child.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML('<h2 id="c">iframe-child</h2>', 'iframe-child'),
  }),
  '/chrome-ref/data-url.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<h1 id="t">data-url</h1>',
        '<script>',
        'window.__kyref_data = "data:text/html;charset=utf-8,%3Ch1%3Edata-url-target%3C%2Fh1%3E";',
        '</script>',
      ].join('\n'),
      'data-url'
    ),
  }),
  '/chrome-ref/post-form.html': () => ({
    type: 'text/html; charset=utf-8',
    body: HTML(
      [
        '<h1 id="t">post-form</h1>',
        '<form action="/chrome-ref/echo" method="post" id="f">',
        '  <input type="hidden" name="field" value="value">',
        '  <input type="submit" id="s" value="go">',
        '</form>',
        '<script>document.getElementById("f").submit();</script>',
      ].join('\n'),
      'post-form'
    ),
  }),
  '/chrome-ref/404.html': () => ({
    type: 'text/html; charset=utf-8',
    status: 404,
    body: HTML('<h1>not found</h1>', '404'),
  }),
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
};

const server = http.createServer((req, res) => {
  const parsed = url.parse(req.url, true);

  if (parsed.pathname === '/chrome-ref/api/data.json') {
    const body = JSON.stringify({ ok: true, n: 1, src: 'chrome-ref' });
    res.writeHead(200, {
      'Content-Type': 'application/json; charset=utf-8',
      'Content-Length': Buffer.byteLength(body),
    });
    res.end(body);
    return;
  }

  if (parsed.pathname === '/chrome-ref/echo' && req.method === 'POST') {
    let chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const body = Buffer.concat(chunks).toString('utf8');
      const out = HTML(`<h1 id="t">echo</h1><pre id="b">${body}</pre>`, 'echo');
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(out);
    });
    return;
  }

  // Serve any file that physically exists under the fixtures root (lets new
  // permanent fixtures be added without touching this router).
  const filePath = path.join(ROOT, path.normalize(parsed.pathname));
  if (filePath.startsWith(ROOT) && fs.existsSync(filePath) && fs.statSync(filePath).isFile()) {
    const ext = path.extname(filePath);
    const mime = {
      '.html': 'text/html; charset=utf-8',
      '.css': 'text/css',
      '.js': 'application/javascript; charset=utf-8',
      '.json': 'application/json; charset=utf-8',
      '.png': 'image/png',
    }[ext] || 'application/octet-stream';
    fs.readFile(filePath, (err, data) => {
      if (err) {
        res.writeHead(500);
        res.end('read error');
        return;
      }
      res.writeHead(200, { 'Content-Type': mime });
      res.end(data);
    });
    return;
  }

  const route = ROUTES[parsed.pathname];
  if (route) {
    const r = route();
    const headers = Object.assign({}, r.headers, { 'Content-Type': r.type });
    res.writeHead(r.status || 200, headers);
    res.end(r.body);
    return;
  }

  res.writeHead(404, { 'Content-Type': 'text/html; charset=utf-8' });
  res.end(HTML('<h1>404</h1>', '404'));
});

server.listen(PORT, '127.0.0.1', () => {
  process.stdout.write(`chrome-ref fixture server listening on http://127.0.0.1:${PORT}\n`);
});
