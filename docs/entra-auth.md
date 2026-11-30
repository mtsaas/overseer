# Microsoft Entra ID Authentication & RBAC

In production (`config.auth.mode: entra`), Overseer validates RS256 Bearer JWTs issued by Microsoft Entra ID using OIDC discovery + cached JWKS (with automatic key-rotation refresh on unseen `kid`). It also serves RFC 9728 OAuth Protected Resource Metadata (`/.well-known/oauth-protected-resource`) and a stateless `/oauth/authorize` + `/oauth/token` proxy that strips MCP's RFC 8707 `resource` parameter for Entra ID compatibility.

---

## 1. Permission Tiers (`AuthorityLevel`)

Claims are evaluated in order from highest to lowest (`Admin` → `Authoritative` → `Contributor`). Within each tier, `roles`, `groups`, and `users` are OR'd.

| Tier | Capabilities | Default Assignment |
| :--- | :--- | :--- |
| **`Admin`** | All `Authoritative` capabilities + add/delete pre-approved hashtags | Matches `adminRoles`, `adminGroups`, or `adminUsers` |
| **`Authoritative`** | Publish directly to live (`Authoritative`) status, approve/reject `Proposed` posts in `/review`, supersede live posts, resolve conflicts | Matches `authoritativeRoles`, `authoritativeGroups`, or `authoritativeUsers` |
| **`Contributor`** | Search live memory, upvote/downvote (humans), report conflicts, submit `Proposed` posts for review | **Default** for any valid authenticated token in your tenant + app |

> **Human vs. autonomous app tokens:** Tokens with `idtyp: "app"` (client-credentials agents) are flagged `is_agent: true` and cannot cast human votes in `/review`. Delegated user tokens (`idtyp: "user"` or omitted) represent humans.

---

## 2. Entra ID App Registration Setup

1. **Create an App Registration** in your Entra tenant.
   - Note the **Directory (tenant) ID** (`tenantId`) and **Application (client) ID** (`clientId`).
2. **Expose an API:**
   - Set the Application ID URI to `api://<client-id>`.
   - Add a delegated scope named `overseer.access` (full scope: `api://<client-id>/overseer.access`).
   - Optionally pre-authorize trusted first-party or MCP client applications.
3. **Restrict who gets `Contributor` access (recommended):**
   - Go to **Enterprise Applications → \<Your Overseer App\> → Properties** and set **Assignment required? = Yes**.
   - Under **Users and groups**, assign your general engineering group (gets `Contributor` automatically), your reviewers/leads group, and your admin group. Entra will block unassigned users before a token is issued.
4. **Choose how to map `Admin` and `Authoritative` tiers:**

### Option A: App Roles assigned to Security Groups (recommended)

Define two App Roles on the App Registration (allowed member types: `Users/Groups` and/or `Applications`):
- `Overseer.Admin`
- `Overseer.Authoritative`

Then assign your Entra Security Groups to those App Roles under **Enterprise Applications → Users and groups**.

**Why this is recommended:**
- Immune to Entra's **200-group JWT overage limit** (when a user is in >200 groups, Entra drops the `groups` claim from the JWT, whereas `roles` is always emitted).
- No hardcoded Security Group GUIDs in your GitOps YAML.

### Option B: Security Group Object IDs (`groups` claim)

If you prefer mapping Entra Security Group Object IDs directly in Helm values:
1. In **App Registration → Token configuration → Add groups claim**, enable **Groups assigned to the application** (`"groupMembershipClaims": "ApplicationGroup"` in the app manifest) for **Access** tokens with **Group ID** format.
   - Using `ApplicationGroup` instead of `SecurityGroup` keeps the token small and avoids the 200-group overage limit as long as only relevant groups are assigned to the Enterprise App.
2. Put **lowercase** Group Object IDs (GUIDs) into `adminGroups` / `authoritativeGroups` (matching is exact string equality, and Entra emits lowercase GUIDs).

---

## 3. Configuration Options

| Helm Value (`config.auth.entra.*`) | Environment Variable | TOML Key (`[auth.entra]`) | Default | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `tenantId` | `ENTRA_TENANT_ID` | `tenant_id` | `""` (**required**) | Entra Tenant ID (GUID). Also validated against the JWT `tid` claim. |
| `clientId` | `ENTRA_CLIENT_ID` | `client_id` | `""` (**required**) | Application (client) ID. Accepts both `{clientId}` and `api://{clientId}` audiences by default. |
| `audience` | `ENTRA_AUDIENCE` | `audience` | `""` | Optional extra accepted `aud` claim value. |
| `authorityHost` | `ENTRA_AUTHORITY_HOST` | `authority_host` | `"https://login.microsoftonline.com"` | Override for sovereign clouds (e.g. `https://login.microsoftonline.us`). |
| `jwksUri` | `ENTRA_JWKS_URI` | `jwks_uri` | `""` | Optional explicit JWKS URL (bypasses OIDC discovery). |
| `adminRoles` | `ENTRA_ADMIN_ROLES` | `admin_roles` | `["Overseer.Admin"]` | Entra App Role values mapped to `Admin`. |
| `authoritativeRoles` | `ENTRA_AUTHORITATIVE_ROLES` | `authoritative_roles` | `["Overseer.Authoritative"]` | Entra App Role values mapped to `Authoritative`. |
| `adminGroups` | `ENTRA_ADMIN_GROUPS` | `admin_groups` | `[]` | Lowercase Entra Security Group Object IDs mapped to `Admin`. |
| `authoritativeGroups` | `ENTRA_AUTHORITATIVE_GROUPS` | `authoritative_groups` | `[]` | Lowercase Entra Security Group Object IDs mapped to `Authoritative`. |
| `adminUsers` | `ENTRA_ADMIN_USERS` | `admin_users` | `[]` | Case-insensitive UPNs, emails, or user OIDs mapped to `Admin`. |
| `authoritativeUsers` | `ENTRA_AUTHORITATIVE_USERS` | `authoritative_users` | `[]` | Case-insensitive UPNs, emails, or user OIDs mapped to `Authoritative`. |
| `scopes` | `ENTRA_SCOPES` | `scopes` | `["api://{clientId}/overseer.access"]` | Scopes advertised in RFC 9728 OAuth metadata. |
| `jwksCacheTtlSecs` | `ENTRA_JWKS_CACHE_TTL_SECS` | `jwks_cache_ttl_secs` | `3600` | JWKS cache TTL in seconds. |

---

## 4. Helm / Argo CD Example

```yaml
config:
  publicUrl: https://overseer.example.com
  auth:
    mode: entra
    entra:
      tenantId: "00000000-0000-0000-0000-000000000000"
      clientId: "11111111-1111-1111-1111-111111111111"
      # Option A: App Roles (recommended)
      adminRoles:
        - "Overseer.Admin"
      authoritativeRoles:
        - "Overseer.Authoritative"
      # Option B: Security Group Object IDs (lowercase GUIDs)
      adminGroups:
        - "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
      authoritativeGroups:
        - "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"
        - "cccccccc-cccc-cccc-cccc-cccccccccccc"
      # Optional individual overrides (UPN, email, or OID)
      adminUsers: []
      authoritativeUsers: []
```
