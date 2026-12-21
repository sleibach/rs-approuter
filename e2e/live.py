"""Run hybrid or CF probes against dedicated service bindings. No credential files."""
import os
import signal
import http.client
import json
import subprocess
import sys
import urllib.parse
import urllib.request
from pathlib import Path
from contextlib import contextmanager
from bindings import lab
from oauth import grant

ROOT=Path(__file__).resolve().parents[1]

@contextmanager
def endpoint(kind,vcap,hybrid,host):
    if not hybrid:
        yield host
        return
    env={"BIND_ADDRESS":"127.0.0.1","PORT":"0","RS_PROVIDER":kind,
         "RS_ORIGIN":"http://127.0.0.1","VCAP_SERVICES":json.dumps(vcap),
         "XS_APP_CONFIG":str(ROOT/"e2e/cf"/(kind+"-app.json"))}
    if kind=="xsuaa":
        env["RS_SUBSCRIPTIONS"]=json.dumps({"directory":str(ROOT/"target/subscriptions"),"tenants":{}})
    app=subprocess.Popen([ROOT/"target/debug/rs-approuter"],env=env,stderr=subprocess.PIPE,text=True)
    try:
        line=app.stderr.readline()
        assert line.startswith("Rust approuter listening"),"hybrid startup failed"
        yield line.split()[-1]
    finally:
        app.send_signal(signal.SIGTERM)
        app.wait(timeout=10)

def run(kind,hybrid):
    vcap,host=lab(kind)
    label="identity" if kind=="ias" else "xsuaa"
    creds=vcap[label][0]["credentials"]
    access=grant(label,creds)
    with endpoint(kind,vcap,hybrid,host) as host:
        def check(path,expected,token=None,extra=None):
            headers={"Accept":"application/json"}
            if hybrid:
                headers["Host"]="127.0.0.1"
            if token:
                headers["Authorization"]="Bearer "+token
            if extra:
                headers.update(extra)
            c=(http.client.HTTPConnection if hybrid else http.client.HTTPSConnection)(host,timeout=35)
            c.request("GET",path,headers=headers)
            res=c.getresponse()
            body=res.read()
            c.close()
            print(kind,"hybrid" if hybrid else "CF",path,res.status,flush=True)
            assert res.status==expected,(kind,path,res.status,expected)
            return res.headers,body
        check("/-/health",200)
        check("/user/currentUser",401)
        check("/user/currentUser",401,"malformed")
        h,_=check("/user/currentUser",303,extra={"Accept":"text/html"})
        assert urllib.parse.urlsplit(h["location"]).hostname==urllib.parse.urlsplit(creds["url"]).hostname
        cookies=[v.split(";",1)[0] for v in h.get_all("set-cookie")]
        assert any(v.startswith("JSESSIONID=") for v in cookies)
        if not hybrid:
            print("affinity cookie",any(v.startswith("__VCAP_ID__=") for v in cookies))
        check("/user/currentUser",200,access)
        check("/restricted",403,access)
        if kind=="xsuaa":
            check("/callback/v1.0/dependencies",401)
            check("/callback/v1.0/dependencies",403,access)
            registry=vcap["saas-registry"][0]["credentials"]
            endpoint_url=registry["saas_registry_url"].rstrip("/")+"/saas-manager/v1/application/subscriptions"
            assert endpoint_url.startswith("https://")
            with urllib.request.urlopen(urllib.request.Request(endpoint_url,headers={"Authorization":"Bearer "+grant("saas-registry",registry)}),timeout=10) as res:
                assert res.status==200
                print("SaaS Registry subscriptions",res.status)
            assert grant("connectivity",vcap["connectivity"][0]["credentials"])
            print("Connectivity client credentials OK")
            check("/user/currentUser",401,grant("destination",vcap["destination"][0]["credentials"]))
            for path,token in [("/catalog?$top=1",None),("/private?$top=1",access)]:
                _,body=check(path,200,token)
                assert len(json.loads(body)["value"])==1
            if not hybrid:
                h,_=check("/catalog?$top=1",200,extra={"x-csrf-token":"fetch"})
                cookies=[v.split(";",1)[0] for v in h.get_all("set-cookie")]
                assert any(v.startswith("__VCAP_ID__=") for v in cookies)
                for _ in range(6):
                    again,_=check("/catalog?$top=1",200,extra={"cookie":"; ".join(cookies),"x-csrf-token":"fetch"})
                    assert again["x-csrf-token"]==h["x-csrf-token"]
if __name__=="__main__":
    assert sys.argv[1] in ("hybrid","cloud")
    for kind in sys.argv[2:] or ("xsuaa","ias"):
        run(kind,sys.argv[1]=="hybrid")
