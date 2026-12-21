import http from "node:http"
import {spawn,execFileSync} from "node:child_process"
import {once} from "node:events"
import {setTimeout as delay} from "node:timers/promises"
import {fileURLToPath} from "node:url"
import assert from "node:assert/strict"

const listen=async s=>{s.listen(0,"127.0.0.1");await once(s,"listening");return s.address().port}
const payload=Buffer.alloc(64*1024,"x")
let offline=false
const backend=http.createServer((req,res)=>{
  if(offline)return req.socket.destroy()
  setTimeout(()=>res.end(payload),10)
})
const url="http://127.0.0.1:"+await listen(backend)
const reserve=http.createServer()
const port=await listen(reserve)
await new Promise(r=>reserve.close(r))
const root=fileURLToPath(new URL("../",import.meta.url))
const router=spawn(root+"target/release/rs-approuter",[],{stdio:"inherit",env:{PORT:String(port),BIND_ADDRESS:"127.0.0.1",
  XS_APP_CONFIG:root+"examples/public.json",destinations:JSON.stringify([{name:"catalog",url}]),RS_MAX_INFLIGHT:"64"}})
const address="http://127.0.0.1:"+port
async function request(){
  const r=await fetch(address+"/api/test",{signal:AbortSignal.timeout(5000)})
  const data=await r.arrayBuffer()
  if(r.ok)assert.equal(data.byteLength,payload.length)
  return r.status
}
try{
  for(let n=0;;n++){
    try {if((await request())===200)break}catch{}
    assert(n<100);await delay(50)
  }
  const seconds=Number(process.env.SOAK_SECONDS||60)
  const memory=[]
  const timer=setInterval(()=>memory.push(Number(execFileSync("ps",["-p",String(router.pid),"-o","rss="]))/1024),1000)
  try {
    for(const phase of ["before","offline","after"]){
      offline=phase==="offline"
      const times=[]
      const start=performance.now(),duration=offline?1000:seconds*500
      await Promise.all(Array.from({length:32},async()=>{
        while(performance.now()-start<duration){
          const t=performance.now()
          assert.equal(await request(),offline?502:200)
          times.push(performance.now()-t)
        }
      }))
      times.sort((a,b)=>a-b)
      console.log(phase,{requests:times.length,p95:times[Math.floor(.95*times.length)],p99:times[Math.floor(.99*times.length)]})
    }
  } finally {clearInterval(timer)}
  console.log("RSS MiB",{peak:Math.max(...memory),last:memory.at(-1)})
  router.kill("SIGTERM")
  const [code]=await once(router,"exit")
  assert.equal(code,0)
} finally {
  if(router.exitCode===null)router.kill()
  backend.closeAllConnections()
  backend.close()
}
