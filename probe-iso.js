const WebSocket = require('./node_modules/ws');
const http = require('http');
async function main() {
  const ver = JSON.parse(await new Promise((res, rej) => {
    http.get({host:'127.0.0.1', port:9333, path:'/json/version'}, r => { let d=''; r.on('data',c=>d+=c); r.on('end',()=>res(d)); }).on('error',rej);
  }));
  const ws = new WebSocket(ver.webSocketDebuggerUrl, {perMessageDeflate:false});
  await new Promise((res,rej)=>{ws.on('open',res);ws.on('error',rej);});
  let id=0; const pending={};
  ws.on('message',m=>{const j=JSON.parse(m);if(j.id&&pending[j.id]){pending[j.id](j);delete pending[j.id];}});
  const send=(method,params,sid)=>new Promise(r=>{const i=++id;pending[i]=r;ws.send(JSON.stringify({id:i,method,params,...(sid?{sessionId:sid}:{})}));});
  const tab=JSON.parse(await new Promise((res,rej)=>http.request({host:'127.0.0.1',port:9333,path:'/json/new?about:blank',method:'PUT'},r=>{let d='';r.on('data',c=>d+=c);r.on('end',()=>res(d));}).on('error',rej).end()));
  const att=await send('Target.attachToTarget',{targetId:tab.targetId,flatten:true});
  const sid=att.result.sessionId;
  await send('Runtime.enable',{},sid);
  await send('Page.enable',{},sid);
  await send('Page.setDocumentContent',{frameId:tab.targetId, html:'<html><body><div id=test>hello</div></body></html>'},sid);
  // create isolated world like puppeteer does
  const iso = await send('Page.createIsolatedWorld',{frameId:tab.targetId, worldName:'puppeteer'},sid);
  console.log('isolated world:', JSON.stringify(iso.result));
  const isoCtx = iso.result?.executionContextId;
  await new Promise(r=>setTimeout(r,300));
  const ev = await send('Runtime.evaluate',{expression:'document.querySelector("#test")?.textContent ?? "NULL"', returnByValue:true, contextId: isoCtx},sid);
  console.log('eval in ISOLATED ctx', isoCtx, ':', JSON.stringify(ev.result?.result?.value), 'exc:', ev.result?.exceptionDetails?.text);
  ws.close(); process.exit(0);
}
main().catch(e=>{console.error(e);process.exit(1);});
