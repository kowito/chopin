# Test-only keys

These key pairs exist solely for chopin-auth's unit tests (RS256/ES256 signing
and JWKS verification). They are not secret and must never be used for
anything else.

- `test-only-rsa-{private,public}.pem` — RSA-2048 (RS256)
- `test-only-ec-{private,public}.pem` — P-256 (ES256), private key in PKCS#8
- `test-only-rsa-jwk-n.txt` — base64url modulus of the RSA key, for JWKS tests (e = AQAB)
