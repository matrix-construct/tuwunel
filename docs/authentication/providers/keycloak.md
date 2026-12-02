# Keycloak

Keycloak is a self-hostable OpenID Connect provider.

## Keycloak configuration

1. Create a client on your Keycloak server:

   - Enable **Client Authentication**.
   - Set **Root URL** to `https://<your.matrix.example.com>`.
   - Add a **Valid Redirect URI**:
     `https://<your.matrix.example.com>/_tuwunel/sso/callback/<client_id>`
   - Set **Web Origins** to `https://<your.matrix.example.com>`.

2. Navigate to the **Credentials** tab and note the **Client Secret**.

3. Note the **realm** you created the client in.

## Tuwunel configuration

Your reverse proxy must forward `/_tuwunel/` to Tuwunel. Register the callback
URL with the provider and use exactly the same URL for `callback_url` below.
See the [callback setup steps](../providers.md#callback).

> [!IMPORTANT]
> Restart Tuwunel after changing `callback_url`. Reloading the configuration
> does not apply the change.

> [!IMPORTANT]
> Check that your Matrix `.well-known` values are being served correctly before
> starting. You can verify them with
> [testmatrix](../../calls/matrix_rtc/troubleshooting.md#testing-your-setup).

> [!WARNING]
> Only use `trusted = true` for identity providers you self-host and fully
> control. See [Linking existing users](../providers.md#linking-existing-users-to-an-identity-provider).

With `trusted = true`, a user can sign in through Keycloak to an existing
Matrix account if their Keycloak username matches its localpart (the username
portion of the Matrix user ID). Tuwunel skips names that
`registration.forbidden_usernames` blocks or that an
[application service](../../appservices.md) reserves. If the user's Keycloak
identity is already linked to the account, they can still sign in through
single sign-on (SSO).

Add the following to your `tuwunel.toml`. Replace the placeholders with the
values from your Keycloak client.

```toml
[[global.identity_provider]]
brand = "Keycloak"
client_id = "<client_id_in_keycloak>"
client_secret = "<client_secret_from_credentials_tab>"
issuer_url = "https://<your.keycloak.example.com>/realms/<realm_name>"
callback_url = "https://<your.matrix.example.com>/_tuwunel/sso/callback/<client_id_in_keycloak>"
trusted = true
```

## Environment variables

If you prefer environment variables (e.g. in `docker-compose.yaml` or a
`tuwunel.env` file):

```env
TUWUNEL_IDENTITY_PROVIDER__0__BRAND="keycloak"
TUWUNEL_IDENTITY_PROVIDER__0__CLIENT_ID="<client_id>"
TUWUNEL_IDENTITY_PROVIDER__0__CLIENT_SECRET="<client_secret>"
TUWUNEL_IDENTITY_PROVIDER__0__ISSUER_URL="https://<your.keycloak.example.com>/realms/<realm_name>"
TUWUNEL_IDENTITY_PROVIDER__0__CALLBACK_URL="https://<your.matrix.example.com>/_tuwunel/sso/callback/<client_id>"
TUWUNEL_IDENTITY_PROVIDER__0__TRUSTED="true"
```
