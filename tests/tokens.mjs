// Ephemeral issuer for offline tests. Only the public key and short-lived test tokens leave this process.
import { generateKeyPairSync, sign } from "node:crypto"
const {privateKey, publicKey} = generateKeyPairSync("rsa", {modulusLength:2048})
const issuer = process.argv[2]
const now = Math.floor(Date.now()/1000)
const encode = value => Buffer.from(JSON.stringify(value)).toString("base64url")
function token(fields, alg="RS256",kid="fixture") {
  const data = encode({alg,kid})+"."+encode({
    iss:issuer,aud:"client",sub:"sam",iat:now,exp:now+600,jti:"example",...fields
  })
  return data+"."+sign("sha256",Buffer.from(data),privateKey).toString("base64url")
}
console.log(JSON.stringify({
  badkey:token({},"RS256","broken"),
  jwks:{keys:[{kid:"broken",kty:"RSA",n:"!",e:"!"},{...publicKey.export({format:"jwk"}),kid:"fixture",use:"sig"}]},
  bearer:token({scope:["demo.Read"],grant_type:"client_credentials"}),
  limited:token({scope:"openid",grant_type:"client_credentials"}),
  callback:token({scope:["demo.Callback"],grant_type:"client_credentials"}),
  wrong:token({aud:"elsewhere"}),future:token({iat:now+3600}),
  other:token({},"RS512"),
  different:token({sub:"other",jti:"different",events:{"http://schemas.openid.net/event/backchannel-logout":{}}}),
  logout:token({events:{"http://schemas.openid.net/event/backchannel-logout":{}}})
}))
