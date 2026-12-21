"""Live client-credentials probe for the two lab apps. Tokens stay in memory."""
import urllib.request
import urllib.parse
import json
import base64
import sys
from bindings import bindings

def grant(service, creds):
    path="/oauth2/token" if service=="identity" else "/oauth/token"
    url=creds["url"].rstrip("/")
    assert url.startswith("https://")
    key=base64.b64encode((creds["clientid"]+":"+creds["clientsecret"]).encode()).decode()
    request=urllib.request.Request(url+path,b"grant_type=client_credentials",{"Authorization":"Basic "+key})
    with urllib.request.urlopen(request,timeout=12) as res:
        return json.load(res)["access_token"]

if __name__=="__main__":
    for kind in sys.argv[1:]:
        data=bindings(kind)
        for label,items in data.items():
            creds=items[0]["credentials"]
            try:
                raw=grant(label,creds)
                print(label,"grant OK")
                if raw.count(".")==2:
                    claims=json.loads(base64.urlsafe_b64decode(raw.split(".")[1]+"=="))
                    aud=claims.get("aud",[])
                    print("fields",sorted(claims),"client audience",creds["clientid"] in aud,"app audience",creds.get("xsappname","-") in aud,"issuer suffix",str(claims.get("iss")).replace(creds["url"],"<issuer>"))
            except OSError as err:
                print(label,type(err).__name__,getattr(err,"code",None))
