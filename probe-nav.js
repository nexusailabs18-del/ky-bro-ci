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
  const tab=JSON.parse(await new Promise((res,rej)=>http.request({host:'127.0.0.1',port:9333,path:'/json/new?http://example.com',method:'PUT'},r=>{let d='';r.on('data',c=>d+=c);r.on('end',()=>res(d));}).on('error',rej).end()));
  const att=await send('Target.attachToTarget',{targetId:tab.targetId,flatten:true});
  const sid=att.result.sessionId;
  await send('Runtime.enable',{},sid);
  await send('Page.enable',{},sid);
  await new Promise(r=>setTimeout(r,3000));
  // get frame tree to find main frame id
  const ft = await send('Page.getFrameTree',{},sid);
  const frameId = ft.result?.frameTree?.frame?.id;
  console.log('frameId:', frameId, 'url:', ft.result?.frameTree?.frame?.url);
  await send('Page.setDocumentContent',{frameId, html:'<html><body><div id=test>hello</div></body></html>'},sid);
  await new Promise(r=>setTimeout(r,500));
  const ev = await send('Runtime.evaluate',{expression:'JSON.stringify({qs:document.querySelector("#test")?.textContent??null,url:location.href})', returnByValue:true},sid);
  console.log('after setContent:', JSON.stringify(ev.result?.result?.value));
  ws.close(); process.exit(0);
}
main().catch(e=>{console.error(e);process.exit(1);});
