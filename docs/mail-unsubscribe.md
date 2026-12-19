# Trusted provider evidence for Mail

Mail uses an optional local adapter. No provider is configured by default.
For [RFC 8058](https://www.rfc-editor.org/rfc/rfc8058.html#section-3), a trusted
service must verify one DKIM signature covering both `List-Unsubscribe`
and `List-Unsubscribe-Post`. It must isolate or remove untrusted authentication
results. Never combine coverage from separate signatures.

## Provisioning

Only enable this integration for a service trusted to attest to the vault's accounts.
Obtain its Ed25519 public key through an authenticated channel independent of mail.
The signing key stays with the service. Protect the files from unauthorized writes.

Append the following suffixes to the full account vault filename, keeping its extension.

| Suffix | Contents |
| --- | --- |
| `.unsubscribe-provider` | Standard Base64 of the raw 32-byte public key, file at most 128 bytes |
| `.unsubscribe-proofs/<message_sha256>.json` | Signed JSON envelope, at most 8192 bytes |

Use regular files and a real directory. Mail reads the files locally.
It never fetches proofs from a message or contacts a provider to obtain them.
Removing the public key disables new approvals. Reopen the message after changes.

## Proof format

The envelope has two fields. Encode both with standard padded Base64.
Sign the exact UTF-8 payload bytes before Base64 encoding.

```json
{"payload":"<encoded assertion>","signature":"<encoded Ed25519 signature>"}
```

Use this assertion schema. Replace the hash placeholders and the sample expiry.
Expiry is in Unix seconds. Unknown fields are rejected.

```json
{
  "purpose": "robotou/mail/one-click/v1",
  "owner_sha256": "<account hash>",
  "message_sha256": "<message hash>",
  "expires_at": 1900000000,
  "untrusted_results_excluded": true,
  "dkim": {
    "valid": true,
    "signed_headers": ["from", "list-unsubscribe", "list-unsubscribe-post"]
  }
}
```

Both hashes are lowercase SHA-256 hex. Hash the exact raw message bytes
as delivered to Mail, including original line endings and body.
For the account hash, use compact UTF-8 JSON in the field order shown,
with the saved address, login and IMAP server. Omit the final newline.
The security value is `tls`, `starttls` or `plain`.

```json
{"address":"me@example.test","login":"me@example.test","server":{"host":"imap.example.test","port":993,"security":"tls"}}
```

## Confirmation and results

Mail requires one HTTPS destination and the exact post value `List-Unsubscribe=One-Click`.
The confirmation expires after two minutes. Mail checks the proof again before sending.
Only public addresses on port 443 are eligible. The direct connection uses the original
hostname for TLS and sends no cookies, credentials or referrer.

Mail records up to 1024 recent attempts in encrypted local storage.
It records an unknown outcome before writing the request to guard against a lost reply.
If a message already has a recorded result, reopening it shows that result.
Use the [manual options](usage.md) if a list requires further action.
