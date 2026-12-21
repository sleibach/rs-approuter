"""Load only the dedicated lab bindings into memory. Never print service credentials."""
import json
import subprocess
import sys
import urllib.request

def cf(*args):
    return subprocess.check_output(["cf", *args],text=True).strip()

def lab(kind):
    if kind not in ("xsuaa","ias"):
        raise ValueError("Unexpected provider")
    app="rs-approuter-ias-e2e" if kind=="ias" else "rs-approuter-e2e"
    guid=cf("app",app,"--guid")
    raw=json.loads(cf("curl",f"/v3/apps/{guid}/env"))
    services=raw["system_env_json"]["VCAP_SERVICES"]
    for group in services.values():
        for binding in group:
            if not binding["name"].startswith("rs-router-test-"):
                raise ValueError("Unexpected service on lab application")
    routes=raw["application_env_json"]["VCAP_APPLICATION"]["application_uris"]
    if len(routes)!=1 or raw["environment_variables"].get("RS_ORIGIN")!="https://"+routes[0]:
        raise ValueError("Check the single lab route and its configured origin")
    return services,routes[0]

def bindings(kind):
    return lab(kind)[0]

if __name__=="__main__":
    for kind in sys.argv[1:]:
        data=bindings(kind)
        for label,items in data.items():
            print(label,sorted(items[0]["credentials"].keys()))
        creds=data["identity" if kind=="ias" else "xsuaa"][0]["credentials"]
        url=creds["url"].rstrip("/")
        assert url.startswith("https://")
        try:
            with urllib.request.urlopen(url+"/.well-known/openid-configuration",timeout=10) as r:
                meta=json.load(r)
                for k,v in meta.items():
                    if k.endswith("_endpoint") or k in ("issuer","jwks_uri"):
                        print(k,str(v).replace(url,"<issuer>"))
        except OSError as e:
            print("Discovery failed",type(e).__name__,getattr(e,"code",None))
