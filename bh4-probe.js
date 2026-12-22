const WebSocket = require('ws');

async function measureLatency(name, fn, iterations = 5) {
  console.log(`  Starting ${name}...`);
  const times = [];
  for (let i = 0; i < iterations; i++) {
    const start = process.hrtime.bigint();
    try {
      await fn();
    } catch (e) {
      console.log(`  ERROR in ${name}: ${e.message}`);
    }
    const end = process.hrtime.bigint();
    times.push(Number(end - start) / 1e6); // ms
  }
  times.sort((a, b) => a - b);
  const p50 = times[Math.floor(times.length * 0.5)];
  const p99 = times[Math.floor(times.length * 0.99)];
  const avg = times.reduce((a, b) => a + b, 0) / times.length;
  const min = times[0];
  const max = times[times.length - 1];
  console.log(`${name}: avg=${avg.toFixed(3)}ms p50=${p50.toFixed(3)}ms p99=${p99.toFixed(3)}ms min=${min.toFixed(3)}ms max=${max.toFixed(3)}ms`);
  return { avg, p50, p99, min, max };
}

function createSession(wsUrl) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(wsUrl);
    let msgId = 1;
    const pending = new Map();
    
    ws.on('open', () => {
      resolve({
        send: (method, params) => {
          const id = msgId++;
          return new Promise((res, rej) => {
            pending.set(id, { res, rej });
            ws.send(JSON.stringify({ id, method, params }));
          });
        },
        on: (method, handler) => {
          ws.on('message', (data) => {
            const msg = JSON.parse(data);
            if (msg.method === method) handler(msg.params);
          });
        },
        once: (method, handler) => {
          ws.on('message', (data) => {
            const msg = JSON.parse(data);
            if (msg.method === method) {
              handler(msg.params);
              ws.removeAllListeners('message');
            }
          });
        },
        detach: () => ws.close(),
        ws
      });
    });
    
    ws.on('message', (data) => {
      const msg = JSON.parse(data);
      if (msg.id && pending.has(msg.id)) {
        const { res, rej } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) rej(new Error(msg.error.message));
        else res(msg.result);
      }
    });
    
    ws.on('error', reject);
    ws.on('close', () => reject(new Error('Connection closed')));
  });
}

async function main() {
  // First get the browser WebSocket URL
  const response = await fetch('http://localhost:9443/json/version');
  const version = await response.json();
  const browserWsUrl = version.webSocketDebuggerUrl;
  console.log('Browser WS URL:', browserWsUrl);
  
  // Connect to browser
  const browserSession = await createSession(browserWsUrl);
  
  // Create a new page target
  const result = await browserSession.send('Target.createTarget', { url: 'about:blank' });
  const targetId = result.targetId;
  console.log('Created target:', targetId);
  
  // Connect to the page target
  const pageWsUrl = `ws://127.0.0.1:9443/devtools/page/${targetId}`;
  const pageSession = await createSession(pageWsUrl);
  
  // Test just DOM.querySelector
  console.log('=== Testing DOM.querySelector ===');
  await measureLatency('DOM.querySelector', async () => {
    await pageSession.send('DOM.getDocument', { depth: -1 });
    await pageSession.send('DOM.querySelector', { nodeId: 1, selector: 'body' });
  }, 5);
  
  // Cleanup
  pageSession.detach();
  browserSession.detach();
  
  console.log('\n=== Done ===');
}

main().catch(e => {
  console.error('FATAL:', e);
  process.exit(1);
});