# Sign-in and accounts

Users are records of an **auth collection**, such as `users`. Signing in returns a token; send
it in the `Authorization` header and every [API rule](filtering.md#api-rules) sees who is
asking. The [SDKs](../sdks.md) do that for you.

<!-- tabs -->

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
```

```py
from slonbase import Slonbase

sb = Slonbase("http://localhost:8090")
```

<!-- /tabs -->

![Signing in returns a token; the app sends it with each request, and the rules see who is asking](../assets/diagrams/sign-in-light.svg)

## Register

Registering is creating a record in the auth collection, so its `createRule` must allow it.

<!-- tabs -->

```js
await sb.collection("users").create({
  email: "carol@example.com",
  password: "a-long-password",
  passwordConfirm: "a-long-password",
  name: "Carol",
});
await sb.collection("users").requestVerification("carol@example.com");
```

```py
sb.collection("users").create(
    {
        "email": "carol@example.com",
        "password": "a-long-password",
        "passwordConfirm": "a-long-password",
        "name": "Carol",
    }
)
sb.collection("users").request_verification("carol@example.com")
```

```sh
curl http://localhost:8090/api/collections/users/records \
  -H "Content-Type: application/json" \
  -d '{"email": "carol@example.com", "password": "a-long-password", "passwordConfirm": "a-long-password", "name": "Carol"}'
```

<!-- /tabs -->

## Sign in with a password

<!-- tabs -->

```js
const auth = await sb.collection("users").authWithPassword("ann@example.com", "secret123");

console.log(auth.record.name); // "Ann"
console.log(sb.authStore.isValid, sb.authStore.token !== ""); // true true
console.log(sb.authStore.record.id);

sb.authStore.clear(); // sign out
```

```py
auth = sb.collection("users").auth_with_password("ann@example.com", "secret123")

print(auth.record.name)  # "Ann"
print(sb.auth_store.is_valid, sb.auth_store.token != "")  # True True
print(sb.auth_store.record.id)

sb.auth_store.clear()  # sign out
```

```sh
curl http://localhost:8090/api/collections/users/auth-with-password \
  -H "Content-Type: application/json" \
  -d '{"identity": "ann@example.com", "password": "secret123"}'
```

<!-- /tabs -->

### POST /api/collections/{collection}/auth-with-password

| Body parameter | Type | Description |
|---|---|---|
| `identity` | string | The email, or another of the collection's identity fields. |
| `password` | string | The password. |

It takes the `expand` and `fields` query parameters.

<!-- tabs -->

```json 200
{
  "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
  "record": {
    "collectionId": "pbc_1m1m03pvwr",
    "collectionName": "users",
    "id": "ann000000000001",
    "email": "ann@example.com",
    "emailVisibility": true,
    "verified": false,
    "name": "Ann",
    "created": "2026-12-24 03:48:40.047Z",
    "updated": "2026-12-24 03:48:40.047Z"
  }
}
```

```json 400
{
  "status": 400,
  "message": "Failed to authenticate.",
  "data": {}
}
```

<!-- /tabs -->

The `400` is the same for a wrong password and for an account that doesn't exist.

## Keeping the user signed in

The SDK stores the token and the record in `sb.authStore`. In a browser it keeps them in
`localStorage`, so a reload stays signed in. The Python SDK keeps them in `sb.auth_store`, in
memory. Refresh the token when your app starts: it proves the account still exists and extends
the session.

<!-- tabs -->

```js
await sb.collection("users").authWithPassword("ann@example.com", "secret123");

sb.authStore.onChange((token, record) => {
  console.log(record ? "signed in" : "signed out");
});

if (sb.authStore.isValid) {
  await sb.collection("users").authRefresh();
}
```

```py
sb.collection("users").auth_with_password("ann@example.com", "secret123")

sb.auth_store.on_change(
    lambda token, record: print("signed in" if record else "signed out")
)

if sb.auth_store.is_valid:
    sb.collection("users").auth_refresh()
```

```sh
curl -X POST http://localhost:8090/api/collections/users/auth-refresh \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### POST /api/collections/{collection}/auth-refresh

Needs a valid token. Answers like [sign-in](#sign-in-with-a-password), with a new token; `401`
without one.

## Sign in with OAuth2

A superuser turns providers on in the collection's settings (Google, Apple, GitHub, Microsoft
and [many more](#providers)). In the provider's console, set the redirect URL to
`https://your-server/api/oauth2-redirect`.

<!-- no-run: needs a provider's account -->
<!-- tabs -->

```js
// in a browser: opens the provider's page in a popup and signs in
await sb.collection("users").authWithOAuth2({ provider: "google" });
```

```py
# in a desktop or command line app: opens the provider's page in the web browser and signs in
sb.collection("users").auth_with_oauth2("google")
```

<!-- /tabs -->

In a mobile app, or where you handle the redirect yourself, as a web app in Python does, send the
code the provider gave back:

<!-- no-run: needs a code from a provider -->
<!-- tabs -->

```js
await sb.collection("users").authWithOAuth2Code("google", code, codeVerifier, redirectURL);
```

```py
sb.collection("users").auth_with_oauth2_code("google", code, code_verifier, redirect_url)
```

<!-- /tabs -->

### POST /api/collections/{collection}/auth-with-oauth2

| Body parameter | Type | Description |
|---|---|---|
| `provider` | string | The provider's name, such as `google`. |
| `code` | string | The code from the provider's redirect. |
| `codeVerifier` | string | The PKCE verifier that goes with the code. |
| `redirectURL` | string | The redirect URL the code was asked with. |
| `createData` | object | Optional fields for the account, if this sign-in creates it. |

### Providers

Google, Apple, GitHub, GitLab, Discord, Microsoft, Facebook, Bitbucket, Twitch,
Spotify, Patreon, Kakao, X (`twitter`), Box, Gitea/Forgejo (`gitea`), Gitee, Instagram
(`instagram2`), Lark, Linear, LiveChat, mailcow (with your URLs), monday.com (`monday`),
Notion, Planning Center (`planningcenter`), Strava, Trakt, WakaTime, Yandex, and any OpenID
Connect provider (`oidc`, `oidc2`, `oidc3` with your URLs), with PKCE (except Linear). An OpenID Connect provider
without a user info URL is read from its validated `id_token`; set `extra.jwksURL` to verify
its signature, `extra.requireSignature` (`true`) to refuse the provider without it, and
`extra.issuers` to accept only some issuers. Any provider can set `extra.httpsOnly` (`true`) to
refuse redirects from `https://` to `http://` on its requests. Client secrets are never returned
by the API.

Only a verified email finds an existing record or becomes a new one's. slonbase doesn't use the
address from Box, Facebook, Linear, Microsoft, Spotify, VK or Yandex, which aren't known to be
verified, and Instagram, Lark, Planning Center, Strava, Trakt and X give none, so with these:

- The account has no email from the provider. Where `email` is required, as it is by default,
  the first sign-in has to send one in `createData`, and the new record isn't verified.
- To use the provider with an account that already exists, verify the account's email, sign in
  to it, then call `auth-with-oauth2` with its token. Later sign-ins with the provider find the
  account by that link.
- Verifying a record removes the provider links made before, and signs it out: an email
  verification, a password reset or an OTP sign-in does. So after a record made with
  `createData.email` is verified, sign in to it another way and link the provider again. A
  password reset gives it a password if `createData` set none.

GitHub's email is read from the account's email list: the public address if it is verified,
else the verified primary one. That needs the `user:email` scope, which slonbase asks for, or
for a GitHub App the "Email addresses" account permission. If your app passes its own `scopes`,
include `user:email`. Without access to the list, the account has no email, as above. If GitHub
fails to answer for another reason, such as a rate limit, the sign-in fails.

GitLab's email is used when the account is confirmed, and Notion's when Notion says it is
verified. A self-hosted GitLab with email confirmation turned off marks every account as
confirmed: use it as a provider only if you trust the addresses in it.

### GET /api/oauth2-redirect

### POST /api/oauth2-redirect

Where the provider sends the browser back to during `authWithOAuth2()` and `auth_with_oauth2()`. You only register its
address with the provider.

## Sign in with a one-time password

The user gets a code by email and types it in. Turn on OTP in the collection's settings.

<!-- tabs -->

```js
const { otpId } = await sb.collection("users").requestOTP("ann@example.com");
```

```py
otp_id = sb.collection("users").request_otp("ann@example.com")
```

```sh
curl http://localhost:8090/api/collections/users/request-otp \
  -H "Content-Type: application/json" \
  -d '{"email": "ann@example.com"}'
```

<!-- /tabs -->

<!-- no-run: needs the code from the email -->
<!-- tabs -->

```js
await sb.collection("users").authWithOTP(otpId, "12345678");
```

```py
sb.collection("users").auth_with_otp(otp_id, "12345678")
```

```sh
curl http://localhost:8090/api/collections/users/auth-with-otp \
  -H "Content-Type: application/json" \
  -d '{"otpId": "npxeaj8s5mhiefo", "password": "12345678"}'
```

<!-- /tabs -->

### POST /api/collections/{collection}/request-otp

Body: `email`.

<!-- tabs -->

```json 200
{ "otpId": "npxeaj8s5mhiefo" }
```

<!-- /tabs -->

### POST /api/collections/{collection}/auth-with-otp

| Body parameter | Type | Description |
|---|---|---|
| `otpId` | string | From `request-otp`. |
| `password` | string | The code from the email. |

### How codes are protected

The code is numeric, sent with the `otp.emailTemplate` (`{OTP}`, `{OTP_ID}`). It's
single-use and it expires. Wrong attempts are counted by client address (an IPv6 one by its
/64). The address that asked for the password has 5. Every other address has 3, and together
they have one for each 20,000 codes there are, at least 15 and at most 95 (by `otp.length`:
15 up to 5 digits, 50 for 6, 95 from 7), so a code takes at most 100 wrong guesses, and using
one up takes 5 addresses or more (32 with the default 8 digits). Keep the default length
where codes matter. Someone who asks for another's code first is the one with 5, and the
owner then has 3, out of what others have left. Behind a reverse proxy, set the
[trusted proxy headers](../configuration.md#application-settings): without them every client has
the proxy's address, and five wrong guesses end a code for everyone. A pending password stops
working when the account's tokens are revoked or its password or address changes.

## Multi-factor sign-in

With MFA on, the first sign-in answers `401` with an `mfaId`. Sign in again with a different
method and pass that id.

<!-- no-run: needs MFA turned on -->
<!-- tabs -->

```js
try {
  await sb.collection("users").authWithPassword("ann@example.com", "secret123");
} catch (err) {
  const mfaId = err.response.mfaId;
  if (!mfaId) throw err;
  const { otpId } = await sb.collection("users").requestOTP("ann@example.com");
  await sb.collection("users").authWithOTP(otpId, codeTheUserTypes, { mfaId });
}
```

```py
from slonbase import SlonbaseError

try:
    sb.collection("users").auth_with_password("ann@example.com", "secret123")
except SlonbaseError as error:
    mfa_id = error.response.get("mfaId")
    if not mfa_id:
        raise
    otp_id = sb.collection("users").request_otp("ann@example.com")
    sb.collection("users").auth_with_otp(otp_id, code_the_user_types, mfa_id=mfa_id)
```

<!-- /tabs -->

`mfa.rule` limits MFA to some records. It is read against the record signing in (also as
`@request.auth`), and it asks for the second method when it holds either without the sign-in
request's query, headers and body or with them. So a request value can add the requirement and
never waive it: `@request.headers.x_trusted != "s3cr"` holds without the header, so it asks for
the second method even when the header is sent.

A stored `mfa.rule` with a back-relation (`comments_via_user`), which an earlier release could
save, asks everyone for the second method until you change it. With none to use,
`slonbase superuser otp <email>` prints a one-time password for a superuser, when one-time
passwords are on for `_superusers`; otherwise a [migration](../migrations.md) can turn MFA off.

### Linked accounts

The accounts a user has linked are records of the `_externalAuths` collection. PocketBase's older
endpoints for them still work.

### GET /api/collections/{collection}/records/{id}/external-auths

### DELETE /api/collections/{collection}/records/{id}/external-auths/{provider}

The record itself or a superuser. A superuser of any role unlinks their own account, only an
owner another superuser's.

## Verify an email, reset a password, change an email

Each is a pair: one call sends an email with a token, a second one, made by your app's page
that the link opens, confirms with it. These emails, and those with a one-time password or about
a new device, go through the SMTP server: set up [mail](../configuration.md#application-settings)
first. Without it they are written to the server's log.

<!-- tabs -->

```js
await sb.collection("users").requestVerification("ann@example.com");
await sb.collection("users").requestPasswordReset("ann@example.com");

// changing the address needs a signed-in user
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
await sb.collection("users").requestEmailChange("ann@new.example.com");
```

```py
sb.collection("users").request_verification("ann@example.com")
sb.collection("users").request_password_reset("ann@example.com")

# changing the address needs a signed-in user
sb.collection("users").auth_with_password("ann@example.com", "secret123")
sb.collection("users").request_email_change("ann@new.example.com")
```

```sh
curl -X POST http://localhost:8090/api/collections/users/request-password-reset \
  -H "Content-Type: application/json" \
  -d '{"email": "ann@example.com"}'
```

<!-- /tabs -->

<!-- no-run: needs the token from the email -->
<!-- tabs -->

```js
await sb.collection("users").confirmVerification(token);
await sb.collection("users").confirmPasswordReset(token, "new-password", "new-password");
await sb.collection("users").confirmEmailChange(token, "secret123");
```

```py
sb.collection("users").confirm_verification(token)
sb.collection("users").confirm_password_reset(token, "new-password", "new-password")
sb.collection("users").confirm_email_change(token, "secret123")
```

<!-- /tabs -->

### POST /api/collections/{collection}/request-verification

Body: `email`. Answers `204`, whether or not the account exists.

### POST /api/collections/{collection}/confirm-verification

Body: `token`, from the email.

### POST /api/collections/{collection}/request-password-reset

Body: `email`. Answers `204`.

### POST /api/collections/{collection}/confirm-password-reset

Body: `token`, `password` and `passwordConfirm`. It signs the account out everywhere.

<!-- tabs -->

```json 400
{
  "status": 400,
  "message": "Failed to reset the password.",
  "data": {
    "token": { "code": "validation_invalid_token", "message": "Invalid or expired token." }
  }
}
```

<!-- /tabs -->

### POST /api/collections/{collection}/request-email-change

Body: `newEmail`; needs a signed-in user.

### POST /api/collections/{collection}/confirm-email-change

Body: `token` and the account's `password`.

## Which sign-in methods are on

Ask before you draw the sign-in form.

<!-- tabs -->

```js
const methods = await sb.collection("users").listAuthMethods();
console.log(methods.password.enabled, methods.otp.enabled, methods.oauth2.providers);
```

```py
methods = sb.collection("users").list_auth_methods()
print(methods["password"]["enabled"], methods["otp"]["enabled"], methods["oauth2"]["providers"])
```

```sh
curl http://localhost:8090/api/collections/users/auth-methods
```

<!-- /tabs -->

### GET /api/collections/{collection}/auth-methods

<!-- tabs -->

```json 200
{
  "password": { "enabled": true, "identityFields": ["email"] },
  "oauth2": { "enabled": false, "providers": [] },
  "mfa": { "enabled": false, "duration": 0 },
  "otp": { "enabled": true, "duration": 180 }
}
```

<!-- /tabs -->

## Sign out everywhere

A token stays valid until it expires. To end every session of an account at once, after a lost
phone for instance, revoke its tokens. The account itself or a superuser may; a superuser's tokens are revoked only by that superuser or an owner. slonbase only.

<!-- tabs -->

```js
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
await sb.collection("users").revokeTokens(sb.authStore.record.id); // signs this client out too
```

```py
sb.collection("users").auth_with_password("ann@example.com", "secret123")
sb.collection("users").revoke_tokens(sb.auth_store.record.id)  # signs this client out too
```

```sh
curl -X POST http://localhost:8090/api/collections/users/records/ann000000000001/revoke-tokens \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### POST /api/collections/{collection}/records/{id}/revoke-tokens

Answers `204`.

## Act as another user

A superuser with the admin or owner role can get a token for an account, to debug what that user sees (only an owner for another superuser's). It can't be
refreshed. Keep it on a trusted server.

<!-- no-run: needs a superuser -->
<!-- tabs -->

```js
await sb.collection("_superusers").authWithPassword("admin@example.com", "admin-password");
const asAnn = await sb.collection("users").impersonate("ann000000000001", 3600);
await asAnn.collection("posts").getFullList();
```

```py
sb.collection("_superusers").auth_with_password("admin@example.com", "admin-password")
as_ann = sb.collection("users").impersonate("ann000000000001", 3600)
as_ann.collection("posts").get_full_list()
```

<!-- /tabs -->

### POST /api/collections/{collection}/impersonate/{id}

| Body parameter | Type | Description |
|---|---|---|
| `duration` | number | Seconds the token lasts, up to a year. |

