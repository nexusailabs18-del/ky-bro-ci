// W56 smoke4 — introspect playwright client connection objects
const { chromium } = require('playwright-core');
(async () => {
  const b = await chromium.connectOverCDP('http://127.0.0.1:9779');
  const s = await b.newBrowserCDPSession();
  const dump = (o, name) => {
    const protos = [];
    let p = o;
    while (p && p !== Object.prototype) { protos.push(p); p = Object.getPrototypeOf(p); }
    const methods = new Set();
    for (const pr of protos) for (const m of Object.getOwnPropertyNames(pr)) if (typeof o[m] === 'function') methods.add(m);
    console.log(name, 'ctor=', o.constructor && o.constructor.name, 'methods=', [...methods].filter(m => /session|send|raw|dispatch|message/i.test(m)).join(','));
  };
  dump(b, 'b');
  dump(b._connection, 'b._connection');
  dump(s, 's');
  dump(s._connection, 's._connection');
  dump(s._channel, 's._channel');
  if (b._connection) console.log('b._connection._sessions?', !!b._connection._sessions, 'createSession?', typeof b._connection.createSession);
  await b.close();
  process.exit(0);
})().catch(e => { console.error('FATAL', e && e.stack || e); process.exit(1); });
