<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# APIs and sign-in

The web server offers one HTTPS API in several versions. **Every request needs a token**, whatever
address it comes from. This page explains the versions, the kinds of tokens, and how to make your
own administrator token when the server is not part of NetEye.

## The versions

| Prefix | What it has | Tokens it takes |
| --- | --- | --- |
| `/v4` | The base: tenants, agents (`sessions`), test cases, measures, tags, time periods, settings, NATS channels, license, log | Signed token of the key file |
| `/v5` | `/v4` plus the OpenTelemetry channels | Signed token of the key file |
| `/v6` | `/v5` plus the agents with their password mask and the screenshot of an agent | Signed token of the key file |
| `/alpha/v1` | The new test cases: test cases, schedules, runs, runners, tokens, packages. Only with `alpha.enabled` | Signed token of the key file, personal access token, token of an identity provider |
| `/v0` to `/v3` | Not served: answer `500` with `{"result": "API VERSION DEPRECATED"}` | |

The handlers are shared: the same request gives the same answer under `/v4`, `/v5` and `/v6`. Use
`/v6` for new work.

The documentation page of the API is `https://<server>/v6/apidocs`, and its OpenAPI document is
`https://<server>/v6/openapi.json`. Both, `/static/`, `GET /alpha/v1/sign-in` and every `OPTIONS`
request are the only ones that need no token. With `alpha.enabled` the document includes
`/alpha/v1`.

## Roles

| Role | May |
| --- | --- |
| `admin` | Everything, on every tenant, and the `super-admin` routes |
| `editor` | Read and change the data of its tenants |
| `viewer` | Read the data of its tenants, but the tags |
| `uploader` | Only upload the reports of runs made outside the server (`POST /alpha/v1/{tenant_name}/runs`) |

Only an administrator, or a personal access token made for all the tenants (below), may act on a
tenant that the token does not list.

## Signed tokens of the key file

This is the token of NetEye, and the way in for every version.

- `Authorization: Bearer <token>`, a JWT signed with **RS512**.
- The signature is checked with the RSA public key `certs/jwt/public.pem` of the configuration
  folder.
- The claim `exp` is required, with no tolerance for clock differences.
- The roles and tenants come from the claims through `mapping.json` (below).
- The name of the user comes from the claim `user`, else `preferred_username`, else `sub`.

On **NetEye**, NetEye signs the tokens: put its public key in `certs/jwt/public.pem` and its role
mapping in `mapping.json`.

The web server reads both files when it starts. Without them every request with a signed token of
the key file is refused (on `/alpha/v1` the personal access tokens and the tokens of an identity
provider still work). After a change, restart the web server.

### mapping.json

`mapping.json` says, with JSONPath expressions on the claims of the token, which roles the user
has and which tenants. A role is given when **every** expression of **at least one** of its groups
finds something.

```json
{
  "role": {
    "admin": [["$.roles[?(@ == 'admin')]"]],
    "editor": [["$.roles[?(@ == 'editor')]"]],
    "viewer": [["$.roles[?(@ == 'viewer')]"]],
    "uploader": [["$.roles[?(@ == 'uploader')]"]]
  },
  "tenants": "$.tenants"
}
```

With this file a token with the claims `{"user": "anna", "roles": ["editor"], "tenants": ["demo"]}`
is an editor of the tenant `demo`.

## Make your own administrator token

Without NetEye, make a key pair once, keep the private key away from the server, and sign
short-lived tokens with it. The server only needs the public key.

**With Python** (any system; on a server of shape 1 the Python of Alyvix 4 already has the package
`cryptography`). Save this as `alyvix_token.py`:

```python
"""Make the token key of Alyvix Server, or sign an administrator token with it."""
import base64
import json
import sys
import time
from pathlib import Path

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding, rsa


def b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


if sys.argv[1:2] == ["keys"]:
    key = rsa.generate_private_key(public_exponent=65537, key_size=3072)
    Path("jwt.key").write_bytes(key.private_bytes(
        serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    Path("public.pem").write_bytes(key.public_key().public_bytes(
        serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo))
elif sys.argv[1:2] == ["token"] and len(sys.argv) >= 4:
    user, hours = sys.argv[2], float(sys.argv[3])
    claims = {"user": user, "roles": ["admin"], "tenants": sys.argv[4:], "exp": int(time.time() + hours * 3600)}
    signing_input = b64(json.dumps({"alg": "RS512", "typ": "JWT"}).encode()) + "." + b64(json.dumps(claims).encode())
    key = serialization.load_pem_private_key(Path("jwt.key").read_bytes(), password=None)
    print(signing_input + "." + b64(key.sign(signing_input.encode(), padding.PKCS1v15(), hashes.SHA512())))
else:
    sys.exit("usage: alyvix_token.py keys | alyvix_token.py token <user> <hours> [tenant ...]")
```

```bash
python alyvix_token.py keys                    # writes jwt.key (secret) and public.pem
python alyvix_token.py token admin 3 > admin.token
```

**With OpenSSL** (Linux):

```bash
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out jwt.key
openssl pkey -in jwt.key -pubout -out public.pem
b64url() { base64 --wrap 0 | tr '+/' '-_' | tr --delete '='; }
header=$(printf '{"alg":"RS512","typ":"JWT"}' | b64url)
claims=$(printf '{"user":"admin","roles":["admin"],"tenants":[],"exp":%d}' $(($(date +%s) + 3 * 3600)) | b64url)
signature=$(printf '%s.%s' "$header" "$claims" | openssl dgst -sha512 -sign jwt.key -binary | b64url)
printf '%s.%s.%s\n' "$header" "$claims" "$signature" > admin.token
```

Then, on the server:

1. Copy `public.pem` to `certs/jwt/public.pem` of the configuration folder
   (`C:\ProgramData\Alyvix\certs\jwt\public.pem` or `/etc/alyvix/certs/jwt/public.pem`).
2. Write the `mapping.json` above into the configuration folder.
3. Restart the web server (`Restart-Service AlyvixWebServer` or
   `systemctl restart alyvix-web-server`).

Keep `jwt.key` like a password: whoever has it can sign tokens of any role. Make tokens that last a
few hours, not months.

## Personal access tokens

For `/alpha/v1` only, a user can make a personal access token instead of signing a JWT, for
scripts and pipelines. A token starts with `axp_`, is shown once, and only its hash is kept.

| Route | Who | Does |
| --- | --- | --- |
| `POST /alpha/v1/super-admin/tokens` | admin | A token with any role, for one tenant or for all (`tenant_id: null`, which the role `admin` needs) |
| `POST /alpha/v1/{tenant_name}/tokens` | a signed-in user of the tenant who may read it (not an `uploader`, not a personal access token) | A token of the user for the tenant, with a role not above the user's own, never `admin` |
| `GET` on the same routes, `DELETE` on `.../tokens/{token_id}` | | List and revoke |

Body: `name` (1 to 100 characters), `role`, `expires_in_days` (1 to 366, default 90), and
`tenant_id` for the administrator route. A personal access token is not accepted by `/v4`, `/v5`
or `/v6`.

## An identity provider

For `/alpha/v1` only, the server can also accept the tokens of an OpenID Connect provider, where
the users of the new test cases sign in. Add to `config.json`:

```json
{
  "alpha": {
    "identity_provider": {
      "issuer": "https://login.example.com/realms/alyvix",
      "jwks_url": "https://login.example.com/realms/alyvix/protocol/openid-connect/certs",
      "audience": "alyvix",
      "mapping": {
        "role": {
          "admin": [["$.alyvix_roles[?(@ == 'alyvix-admin')]"]],
          "editor": [["$.alyvix_roles[?(@ == 'alyvix-editor')]"]],
          "viewer": [["$.alyvix_roles[?(@ == 'alyvix-viewer')]"]]
        },
        "tenants": "$.alyvix_tenants"
      }
    }
  }
}
```

- `issuer` must equal the `iss` of the tokens, letter for letter; `audience` must be in `aud`.
- `jwks_url` is the `jwks_uri` of the discovery document of the provider, over HTTPS (plain
  `http://` only for a provider on `localhost`, `127.0.0.1` or `[::1]`). The web
  server reads the keys from there, keeps them for one hour, and reads them again when a token names
  a key it does not know (at most once a minute).
- Signatures with a private key only (RS256, RS384, RS512, PS256, PS384, PS512, ES256, ES384); a
  shared secret is never accepted. A clock difference of 60 seconds is tolerated.
- `mapping` is written like `mapping.json`. It reads the claims of the **ID token**: that is the
  token that Alyvix Studio sends after the sign-in. A claim that the provider puts only into its
  access token is not seen.
- A user with the role `admin` acts on every tenant, whatever tenants the token names. An editor
  or a viewer acts only on the tenants that the token names.

The web server must reach the provider over HTTPS (see [Requirements](Requirements#ports-and-firewall)).
It trusts the certificate authorities of the machine. When the certificate of the provider comes
from an authority of your company, add that authority to the ones of the machine (on Ubuntu:
copy it to `/usr/local/share/ca-certificates/` with the ending `.crt` and run
`sudo update-ca-certificates`), then restart the web server.

### With Keycloak

Keycloak puts neither the roles nor the groups of a user into the ID token by itself. The
`mapping` above works with this setup of the realm:

1. Create the realm roles `alyvix-admin`, `alyvix-editor` and `alyvix-viewer`, and give each user
   one of them.
2. Create one group for each tenant, with the name of the tenant, and put each user into the
   groups of the tenants that the user works on.
3. Create the client of Alyvix; its client ID is the `audience`. In the client, open **Client
   scopes**, then the dedicated scope of the client, and add two mappers:
   - **User Realm Role**: token claim name `alyvix_roles`, **Multivalued** on, **Add to ID token**
     on.
   - **Group Membership**: token claim name `alyvix_tenants`, **Full group path** off, **Add to ID
     token** on.
4. `issuer` is `https://<address of Keycloak>/realms/<realm>`, and `jwks_url` is the same address
   followed by `/protocol/openid-connect/certs`.

When Keycloak gets a new signing key, the server takes the tokens signed with it within one
minute, without a restart.
