These are public, test-only ECDSA P-256 fixtures. Never use the private key in a
real deployment. The same key is deliberately included in local/E2E configs.

The PKCS#8 key and independent DER signature were generated with OpenSSL:

```sh
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out test-key.pem
openssl pkcs8 -topk8 -nocrypt -in test-key.pem -outform DER -out p256-test-key.pk8
openssl dgst -sha256 -sign test-key.pem -out p256-signature.der p256-message.txt
```

## `secctx_bin_v1/`

Golden `x-secctx-bin` version 1 blobs, produced by `encode_bin` on `main` (`7ff69dfc4`), before
`SecurityContext` gained `expires_at`. They pin the v1 wire layout byte for byte: `tests/bin_codec.rs`
decodes each one and re-encodes it to the same bytes. Never regenerate them from newer code — a change to
the v1 layout needs a new codec version, not new fixtures.

Every blob uses subject `0b6f0000-0000-4000-8000-000000000001` and tenant
`7c1e0000-0000-4000-8000-000000000002`, built with a bearer token (which the codec never encodes):

| File | `subject_type` | `token_scopes` |
|---|---|---|
| `no_subject_type_empty_scopes.bin` | none | `[]` |
| `no_subject_type_wildcard.bin` | none | `["*"]` |
| `no_subject_type_narrow.bin` | none | `["read:events", "write:events"]` |
| `user_empty_scopes.bin` | `user` | `[]` |
| `user_wildcard.bin` | `user` | `["*"]` |
| `service_narrow.bin` | `service` | `["billing.read", "orders.write"]` |
