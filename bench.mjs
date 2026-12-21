import http from 'node:http'
import { spawn, execFileSync } from 'node:child_process'
import { resolve } from 'node:path'
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs'
import { setTimeout as sleep } from 'node:timers/promises'

const cwd = mkdtempSync('target/bench-')
const body = 'a'.repeat(1024)
const server = http.createServer((req, res) => {
  if (req.url !== '/books') res.statusCode = 404
  if (Number(process.env.DELAY_MS)) setTimeout(() => res.end(body), Number(process.env.DELAY_MS))
  else res.end(body)
})
await new Promise(done => server.listen(0, '127.0.0.1', done))
const destinations = JSON.stringify([{name:'bench',url:'http://127.0.0.1:'+server.address().port}])
writeFileSync(cwd+'/xs-app.json', JSON.stringify({
  authenticationMethod:'none',
  routes:[{source:'^/api/(.*)$',target:'/$1',destination:'bench',authenticationType:'none',csrfProtection:false}]
}))
const children = []
const agent = new http.Agent({keepAlive:true,maxSockets:32})
function request(port) {
  return new Promise((done,fail) => {
    http.get({host:'127.0.0.1',port,path:'/api/books',agent,timeout:5000}, res => {
      let result = ''
      res.on('data', chunk => {result += chunk})
      res.on('end', () => res.statusCode===200 && result===body ? done() : fail(Error('Invalid response '+res.statusCode)))
      res.on('error',fail)
    }).on('timeout',function(){this.destroy(Error('timeout'))}).on('error',fail)
  })
}
try {
  for (const [command,...args] of [[process.execPath,resolve(process.argv[2])],[resolve('target/release/rs-approuter')]]) {
    const port = 15971+children.length
    const proc = spawn(command,args,{cwd,stdio:'inherit',env:{PATH:process.env.PATH,PORT:String(port),destinations,DISABLE_CONNECTION_REUSE:'false',TOKIO_WORKER_THREADS:'1',XS_APP_LOG_LEVEL:'error'}})
    children.push({port,proc})
    for (let i=0;;i++) {
      try { await request(port); break }
      catch(e) { if(i>=40 || proc.exitCode!==null) throw e; await sleep(100) }
    }
  }
  for(const i of [0,1,1,0,0,1,1,0]){
    const {proc,port}=children[i]
    const start=performance.now(), samples=[]
    await Promise.all(Array.from({length:32},async()=>{
      while(performance.now()-start<2000){
        const t=performance.now()
        await request(port)
        samples.push(performance.now()-t)
      }
    }))
    const rps=Math.round(1000*samples.length/(performance.now()-start))
    samples.sort((a,b)=>a-b)
    const rssMiB=Number(execFileSync('ps',['-o','rss=','-p',String(proc.pid)]))/1024
    console.log('RESULT',i?'Rust':'SAP',{rps,p95ms:samples[Math.floor(samples.length*.95)],rssMiB})
  }
} finally {
  for(const {proc} of children) proc.kill()
  agent.destroy()
  server.close()
  rmSync(cwd,{recursive:true})
}
