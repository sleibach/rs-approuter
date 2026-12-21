// Differential contract tests. Never run these against customer applications.
import {spawn} from "node:child_process"
import http from "node:http"
import {once} from "node:events"
import {mkdtempSync,writeFileSync,rmSync} from "node:fs"
import {fileURLToPath} from "node:url"
import {tmpdir} from "node:os"
import {join} from "node:path"
import {setTimeout as delay} from "node:timers/promises"
import assert from "node:assert/strict"

const cwd=mkdtempSync(join(tmpdir(),"router-compare-"))
const children=[]
const listen=async s=>{s.listen(0,"127.0.0.1");await once(s,"listening");return "http://127.0.0.1:"+s.address().port}
const backend=http.createServer(async(req,res)=>{
  let data=""
  for await (const chunk of req) data+=chunk
  res.setHeader("Content-Type","application/json")
  res.setHeader("ETag",'"catalog"')
  if(req.headers["if-none-match"]==='"catalog"') return res.writeHead(304).end()
  res.statusCode=Number(req.url.match(/^\/status\/(\d+)/)?.[1]||200)
  res.end(JSON.stringify({method:req.method,url:req.url,data}))
})
const destinations=JSON.stringify([{name:"api",url:await listen(backend)}])
writeFileSync(join(cwd,"xs-app.json"),JSON.stringify({
  authenticationMethod:"none",
  routes:[{source:"^/api/(.*)$",target:"/$1",destination:"api",authenticationType:"none",csrfProtection:false}]
}))
async function launch(bin,...args){
  const reserve=http.createServer()
  const url=await listen(reserve)
  await new Promise(resolve=>reserve.close(resolve))
  const child=spawn(bin,args,{cwd,stdio:"inherit",env:{PATH:process.env.PATH,PORT:new URL(url).port,
    destinations,DISABLE_CONNECTION_REUSE:"false",XS_APP_LOG_LEVEL:"error",BIND_ADDRESS:"127.0.0.1"}})
  children.push(child)
  for(let i=0;i<80&&child.exitCode===null;i++){
    try {const r=await fetch(url+"/api/warmup");await r.text();if(r.status===200)return url} catch{}
    await delay(100)
  }
  throw Error("start failed: "+bin)
}
async function probe(url,method,path,headers={}){
  const body=["GET","HEAD","OPTIONS"].includes(method)?undefined:'{"id":42}'
  const r=await fetch(url+path,{method,headers:{"content-type":"application/json",...headers},body,redirect:"manual",signal:AbortSignal.timeout(6000)})
  const data=await r.text()
  if(path==="/missing")return {status:r.status}
  return {status:r.status,etag:r.headers.get("etag"),data}
}
try{
  const path=p=>fileURLToPath(new URL(p,import.meta.url))
  const sap=await launch(process.execPath,path("./node_modules/@sap/approuter/approuter.js"))
  const rust=await launch(path("../target/release/rs-approuter"))
  const cases=[
    ...["GET","HEAD","POST","PUT","PATCH","DELETE","OPTIONS"].map(method=>[method,"/api/books"]),
    ...[201,202,204,400,403,404,409,422,429,500,502,503].map(n=>["GET","/api/status/"+n]),
    ["GET","/api/books?$top=1&$filter=title%20eq%20%27abc%27"],
    ["GET","/api/books?q=a%26b&q=a+b"],
    ["GET","/api/books",{"if-none-match":'"catalog"'}],
    ["GET","/api/files/my%20file"],["GET","/missing"]
  ]
  let differences=0
  for (const test of cases){
    const [actual,expected]=await Promise.all([rust,sap].map(url=>probe(url,...test)))
    try {assert.deepEqual(actual,expected)}
    catch{console.error("DIFF",test,actual,expected);differences++}
  }
  console.log(cases.length-differences,"of",cases.length,"HTTP comparisons matched")
  assert.equal(differences,0)
} finally {
  for(const proc of children)proc.kill("SIGTERM")
  backend.closeAllConnections()
  backend.close()
  rmSync(cwd,{recursive:true})
}
