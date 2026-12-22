const WebSocket = require('./node_modules/ws');
const http = require('http');
const port = 9333;
async function main() {
  const ver = await new Promise((res, rej) => {
    http.get({host:'127.0.0.1', port, path:'/json/version'}, r => { let d=''; r.on('data',c=>d+=c); r.on('end',()=>res(d)); }).on('error',rej);
  });
  const ws = new WebSocket(JSON.parse(ver).webSocketDebuggerUrl, {perMessageDeflate:false});
  await new Promise((res,rej)=>{ws.on('open',res);ws.on('error',rej);});
  let id=0; const pending={};
  ws.on('message',m=>{
    const j=JSON.parse(m);
    if(j.id && pending[j.id]){pending[j.id](j);delete pending[j.id];}
    if(j.method==='Page.lifecycleEvent'){console.log('LIFECYCLE:',j.params.name,j.params.timestamp);}
    if(j.method==='Page.loadEventFired'){console.log('LOAD_EVENT:',j.params.timestamp);}
    if(j.method==='Page.domContentEventFired'){console.log('DCL:',j.params.timestamp);}
  });
  const send=(method,params,sessionId)=>new Promise(r=>{
    const i=++id;
    pending[i]=r;
    let paramsWithSession = params;
    if (sessionId) {
      paramsWithSession = {...params, sessionId};
    }
    ws.send(JSON.stringify({id:i,method,params:paramsWithSession}));
  });
  await send('Target.setAutoAttach',{autoAttach:true,flatten:true,waitForDebuggerOnStart:false});
  const tab=JSON.parse(await new Promise((res,rej)=>http.request({host:'127.0.0.1',port,path:'/json/new?about:blank',method:'PUT'},r=>{let d='';r.on('data',c=>d+=c);r.on('end',()=>res(d));}).on('error',rej).end()));
  const att=await send('Target.attachToTarget',{targetId:tab.targetId,flatten:true});
  const sid=att.sessionId;
  await send('Page.enable',{},sid);
  await send('Page.navigate',{url:'https://example.com'},sid);
  await new Promise(r=>setTimeout(r,10000));
  ws.close();
}
main().catch(console.error);
