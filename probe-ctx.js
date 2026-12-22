const WebSocket = require('./node_modules/ws');
const http = require('http');
async function main() {
  const ver = JSON.parse(await new Promise((res, rej) => {
    http.get({host:'127.0.0.1', port:9333, path:'/json/version'}, r => { let d=''; r.on('data',c=>d+=c); r.on('end',()=>res(d)); }).on('error',rej);
  }));
  const ws = new WebSocket(ver.webSocketDebuggerUrl, {perMessageDeflate:false});
  await new Promise((res,rej)=>{ws.on('open',res);ws.on('error',rej);});
  let id=0; const pending={}; const ctxs={};
  ws.on('message',m=>{const j=JSON.parse(m);if(j.id&&pending[j.id]){pending[j.id](j);delete pending[j.id];}if(j.method==='Runtime.executionContextCreated'){const c=j.params.context;ctxs[c.id]=c;console.log('CTX created:',c.id,c.name,c.auxData);}});
  const send=(method,params,sid)=>new Promise(r=>{const i=++id;pending[i]=r;ws.send(JSON.stringify({id:i,method,params,...(sid?{sessionId:sid}:{})}));});
  const tab=JSON.parse(await new Promise((res,rej)=>http.request({host:'127.0.0.1',port:9333,path:'/json/new?about:blank',method:'PUT'},r=>{let d='';r.on('data',c=>d+=c);r.on('end',()=>res(d));}).on('error',rej).end()));
  const att=await send('Target.attachToTarget',{targetId:tab.targetId,flatten:true});
  const sid=att.result.sessionId;
  await send('Runtime.enable',{},sid);
  await send('Page.enable',{},sid);
  await new Promise(r=>setTimeout(r,300));
  console.log('contexts before setContent:', Object.keys(ctxs));
  const frameId = tab.targetId;
  await send('Page.setDocumentContent',{frameId, html:'<html><body><div id=test>hello</div></body></html>'},sid);
  await new Promise(r=>setTimeout(r,500));
  console.log('contexts after setContent:', Object.keys(ctxs));
  // evaluate in the (possibly new) main context
  const lastCtx = Object.keys(ctxs).map(Number).sort((a,b)=>b-a)[0];
  const ev = await send('Runtime.evaluate',{expression:'document.querySelector("#test")?.textContent', returnByValue:true, contextId: lastCtx},sid);
  console.log('eval in ctx', lastCtx, ':', JSON.stringify(ev.result?.result?.value), 'exception:', JSON.stringify(ev.result?.exceptionDetails?.text));
  // also try without contextId
  const ev2 = await send('Runtime.evaluate',{expression:'document.querySelector("#test")?.textContent', returnByValue:true},sid);
  console.log('eval default ctx:', JSON.stringify(ev2.result?.result?.value));
  ws.close(); process.exit(0);
}
main().catch(e=>{console.error(e);process.exit(1);});
