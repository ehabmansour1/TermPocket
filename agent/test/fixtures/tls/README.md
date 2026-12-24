# Test TLS fixtures (tests only)

A throw-away certificate authority and one leaf certificate for the TLS stand-in relay of the conformance
suite (`agent/test/conformance/tlsfront.mjs`, `82-relay-client`). **They protect nothing.** The private key
is committed on purpose. Nothing outside the tests trusts this CA: the door trusts it only when it is started
with `--test --test-extra-root ca.pem` (a `test-knobs` build), and Node only with `NODE_EXTRA_CA_CERTS`
in a test's environment.

| File | What |
|---|---|
| `ca.pem` | CA certificate, X.509 v3, `basicConstraints=critical,CA:true`, `keyUsage=keyCertSign,cRLSign`, P-256, 20 years |
| `relay.pem` | leaf certificate signed by the CA: `CN=localhost`, **SAN `IP:127.0.0.1` and `DNS:localhost`** (webpki ignores the CN and refuses a leaf without a matching SAN; Node does too), `extendedKeyUsage=serverAuth`, `CA:false` |
| `relay-key.pem` | the leaf's private key (PKCS#8, P-256, no passphrase) |

The CA's private key was deleted after signing: a new leaf needs a new CA (regenerate all three).

## How they were made (OpenSSL 3)

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -keyout ca-key.tmp -out ca.pem -days 7305 -subj "/CN=TermPocket test CA (tests only)" \
  -addext "basicConstraints=critical,CA:true" -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -addext "subjectKeyIdentifier=hash"
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -keyout relay-key.pem -out relay.csr.tmp -subj "/CN=localhost"
cat > ext.tmp <<'EOF'
basicConstraints=critical,CA:false
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1,DNS:localhost
authorityKeyIdentifier=keyid
subjectKeyIdentifier=hash
EOF
openssl x509 -req -in relay.csr.tmp -CA ca.pem -CAkey ca-key.tmp -CAcreateserial \
  -out relay.pem -days 7300 -extfile ext.tmp
rm -f ca-key.tmp relay.csr.tmp ext.tmp ca.srl
openssl verify -CAfile ca.pem relay.pem
```

Made on 2026-12-24; the leaf is valid until 2046-12, the CA a little longer.
