# Sign-in and accounts

Users are records of an **auth collection**, such as `users`. Signing in returns a token; send
it in the `Authorization` header and every [API rule](filtering.md#api-rules) sees who is
asking. The SDK does that for you.

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
```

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
`localStorage`, so a reload stays signed in. Refresh the token when your app starts: it proves
the account still exists and extends the session.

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
and [many more](../api.md#sign-in)). In the provider's console, set the redirect URL to
`https://your-server/api/oauth2-redirect`.

<!-- no-run: needs a provider's account -->
<!-- tabs -->

```js
// in a browser: opens the provider's page in a popup and signs in
await sb.collection("users").authWithOAuth2({ provider: "google" });
```

<!-- /tabs -->

In a mobile app, or where you handle the redirect yourself, send the code the provider gave
back:

<!-- no-run: needs a code from a provider -->
<!-- tabs -->

```js
await sb.collection("users").authWithOAuth2Code("google", code, codeVerifier, redirectURL);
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

## Sign in with a one-time password

The user gets a code by email and types it in. Turn on OTP in the collection's settings.

<!-- tabs -->

```js
const { otpId } = await sb.collection("users").requestOTP("ann@example.com");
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

```sh
curl http://localhost:8090/api/collections/users/auth-with-otp \
  -H "Content-Type: application/json" \
  -d '{"otpId": "npxeaj8s5mhiefo", "password": "12345678"}'
```

<!-- /tabs -->

### POST /api/collections/{collection}/request-otp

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

<!-- /tabs -->

## Verify an email, reset a password, change an email

Each is a pair: one call sends an email with a token, a second one, made by your app's page
that the link opens, confirms with it. Set up [mail](../configuration.md#application-settings)
first; without it the emails are written to the server's log.

<!-- tabs -->

```js
await sb.collection("users").requestVerification("ann@example.com");
await sb.collection("users").requestPasswordReset("ann@example.com");

// changing the address needs a signed-in user
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
await sb.collection("users").requestEmailChange("ann@new.example.com");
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

<!-- /tabs -->

### POST /api/collections/{collection}/request-verification

Body: `email`. Answers `204`, whether or not the account exists. `confirm-verification` takes
`token`.

### POST /api/collections/{collection}/request-password-reset

Body: `email`. Answers `204`. `confirm-password-reset` takes `token`, `password` and
`passwordConfirm`; it signs the account out everywhere.

### POST /api/collections/{collection}/request-email-change

Body: `newEmail`; needs a signed-in user. `confirm-email-change` takes `token` and `password`.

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

## Which sign-in methods are on

Ask before you draw the sign-in form.

<!-- tabs -->

```js
const methods = await sb.collection("users").listAuthMethods();
console.log(methods.password.enabled, methods.otp.enabled, methods.oauth2.providers);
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
phone for instance, revoke its tokens. The account itself or a superuser may. slonbase only.

<!-- tabs -->

```js
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
await sb.send(`/api/collections/users/records/${sb.authStore.record.id}/revoke-tokens`, {
  method: "POST",
});
sb.authStore.clear();
```

```sh
curl -X POST http://localhost:8090/api/collections/users/records/ann000000000001/revoke-tokens \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### POST /api/collections/{collection}/records/{id}/revoke-tokens

Answers `204`.

## Act as another user

A superuser can get a token for any account, to debug what that user sees. It can't be
refreshed. Keep it on a trusted server.

<!-- no-run: needs a superuser -->
<!-- tabs -->

```js
await sb.collection("_superusers").authWithPassword("admin@example.com", "admin-password");
const asAnn = await sb.collection("users").impersonate("ann000000000001", 3600);
await asAnn.collection("posts").getFullList();
```

<!-- /tabs -->

### POST /api/collections/{collection}/impersonate/{id}

| Body parameter | Type | Description |
|---|---|---|
| `duration` | number | Seconds the token lasts, up to a year. |
