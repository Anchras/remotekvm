# Server API Specification

## Authentication

Requests under `/api` require a RemoteKVM session in the
`Authorization: Bearer <jwt_token>` header. The server issues the token after
browser sign-in. Health and login endpoints are public. The agent WebSocket
uses a machine registration token and the client WebSocket uses the session JWT.

## Endpoints

### Health

#### `GET /health`

Returns server health status.

**Response:**
```json
{
  "status": "ok",
  "version": "0.0.1",
  "dependencies": {"database": "ok"},
  "timestamp": "2026-05-16T12:00:00Z"
}
```

### Anchras sign-in

#### `GET /auth/login?redirect_uri=<encoded-loopback-url>`

The native client opens a listener on an ephemeral port and supplies
`http://127.0.0.1:<port>/callback` as the URL-encoded redirect. The server
sets a short-lived HttpOnly cookie and redirects the browser to Anchras
with a PKCE challenge, state and nonce. Invalid callbacks receive HTTP 400.

#### `GET /auth/anchras/callback?code=...&state=...&iss=...`

The server checks the browser cookie, single-use state and issuer, exchanges
the authorization code, and verifies the signed identity. On success it
redirects to the loopback listener with a RemoteKVM session in the `token`
query parameter. Cancellation returns `error=access_denied`. Invalid or replayed
credentials receive HTTP 401. Never log the callback URL.

The hosted service uses Anchras. Only legacy servers configured for WorkOS
mount `/auth/workos/callback`.

### User

#### `GET /api/me`

Returns the current user and their RemoteKVM organization memberships.

**Response:**
```json
{
  "id": "uuid",
  "workos_user_id": "anchras:<subject-uuid>",
  "email": "user@example.com",
  "first_name": "User",
  "last_name": "Name",
  "avatar_url": "https://...",
  "organizations": [
    {
      "id": "uuid",
      "workos_org_id": "org_xxxxxxxx",
      "name": "Acme Corp",
      "slug": "acme-corp",
      "role": "member"
    }
  ]
}
```

### Machines

#### `GET /api/machines`

List all machines accessible to the current user:
- Personal machines (where `user_id` matches)
- Organization machines (where `organization_id` matches user's orgs)

**Response:**
```json
{
  "machines": [
    {
      "id": "uuid",
      "name": "Workstation",
      "hostname": "DESKTOP-ABC123",
      "tailscale_ip": "100.x.x.x",
      "platform": "windows",
      "online": true,
      "last_seen": "2026-05-16T11:55:00Z",
      "owner": {
        "id": "uuid",
        "name": "User Name"
      },
      "organization": {
        "id": "uuid",
        "name": "Acme Corp"
      }
    }
  ]
}
```

#### `POST /api/machines`

Register a new machine. Called by the agent during first setup.

**Request:**
```json
{
  "name": "Workstation",
  "hostname": "DESKTOP-ABC123",
  "platform": "windows",
  "tailscale_ip": "100.x.x.x"
}
```

**Response:**
```json
{
  "id": "uuid",
  "registration_token": "rkvm_xxxxxxxxxxxx"
}
```

#### `GET /api/machines/{id}`

Get details for a specific machine.

#### `POST /api/machines/{id}/connect`

Request a connection to a machine. The server will forward this to the agent.

**Response:**
```json
{
  "session_id": "uuid",
  "status": "pending"
}
```

#### `DELETE /api/machines/{id}`

Delete a machine registration. Its agent is disconnected.

#### `POST /api/machines/{id}/rotate-token`

Replace the registration token. Only the machine's owner can do this. The
response has the same fields as registration. The old token stops working, and
an agent connected with it is disconnected before the response is sent. Restart
the agent with the new token.

With several server instances, an agent connected to another instance is
disconnected at its next ping.

### Organizations

RemoteKVM maintains its own memberships and invitations.

#### `GET /api/organizations`

List organizations the user is a member of.

**Response:**
```json
{
  "organizations": [
    {
      "id": "uuid",
      "workos_org_id": "org_xxxxxxxx",
      "name": "Acme Corp",
      "slug": "acme-corp",
      "role": "member",
      "plan": "pro"
    }
  ]
}
```

#### `GET /api/organizations/{id}/members`

List members of an organization.

**Response:**
```json
{
  "members": [
    {
      "user_id": "uuid",
      "email": "member@example.com",
      "name": "Member Name",
      "role": "admin"
    }
  ]
}
```

### Billing

#### `GET /api/billing/subscription`

Get current subscription details.

#### `POST /api/billing/checkout`

Create a Stripe Checkout session.

**Request:**
```json
{
  "plan": "pro",
  "billing_period": "monthly"
}
```

**Response:**
```json
{
  "checkout_url": "https://checkout.stripe.com/..."
}
```

#### `POST /api/billing/portal`

Create a Stripe Customer Portal session.

**Response:**
```json
{
  "portal_url": "https://billing.stripe.com/..."
}
```

### Webhooks

#### `POST /webhooks/stripe`

Stripe webhook endpoint.

#### `POST /webhooks/workos` (Post-MVP)

WorkOS webhooks for live sync of user/org changes.

---

## WebSocket Protocol

The server sends a WebSocket ping on both endpoints at an interval of one third
of `SIGNALING_TTL_SECONDS`, but never less than 10 seconds. With the default TTL
that is every 30 seconds. It closes a connection that
has sent nothing, including pongs, for three intervals. Clients must keep reading
the socket so that their WebSocket library can answer.

A machine has one agent connection. When a second one registers with the same
token, the server closes the first with code 4001. An agent should reconnect
after any other loss, but not after that code.

### Agent Connection

**URL:** `wss://server/agent`

**Headers:**
```
Authorization: Bearer <registration_token>
```

**Messages (Server → Agent):**

#### `ConnectRequest`
```json
{
  "type": "connect_request",
  "session_id": "uuid",
  "client_id": "uuid",
  "offer": "<sdp_offer>"
}
```

#### `Heartbeat`
```json
{
  "type": "heartbeat"
}
```

**Messages (Agent → Server):**

#### `Hello`
```json
{
  "type": "hello",
  "machine_id": "uuid",
  "version": "0.1.0"
}
```

#### `SignalingAnswer`
```json
{
  "type": "signaling_answer",
  "session_id": "uuid",
  "answer": "<sdp_answer>"
}
```

#### `IceCandidate`
```json
{
  "type": "ice_candidate",
  "session_id": "uuid",
  "candidate": "<ice_candidate>"
}
```

#### `MachineStatus`
```json
{
  "type": "machine_status",
  "online": true,
  "tailscale_ip": "100.x.x.x"
}
```

### Client Connection

**URL:** `wss://server/client`

**Headers:**
```
Authorization: Bearer <jwt_token>
```

**Messages (Server → Client):**

#### `MachineList`
```json
{
  "type": "machine_list",
  "machines": [...]
}
```

#### `ConnectResponse`
```json
{
  "type": "connect_response",
  "session_id": "uuid",
  "status": "accepted",
  "answer": "<sdp_answer>"
}
```

#### `IceCandidate`
```json
{
  "type": "ice_candidate",
  "session_id": "uuid",
  "candidate": "<ice_candidate>"
}
```

**Messages (Client → Server):**

#### `Hello`
```json
{
  "type": "hello"
}
```

#### `ConnectRequest`
```json
{
  "type": "connect_request",
  "machine_id": "uuid"
}
```

#### `SignalingOffer`
```json
{
  "type": "signaling_offer",
  "session_id": "uuid",
  "offer": "<sdp_offer>"
}
```

#### `IceCandidate`
```json
{
  "type": "ice_candidate",
  "session_id": "uuid",
  "candidate": "<ice_candidate>"
}
```

### Signaling State

Agent and client WebSocket sender channels are process-local. In production,
set `REDIS_URL` to persist ephemeral presence and routing metadata with TTLs:
`remotekvm:signaling:agent:{machine_id}` and
`remotekvm:signaling:session:{session_id}`. This lets operators see which
server instance owns an agent/session and supports load-balancer affinity, but
it does not move WebSocket delivery through Redis. Until a cross-instance
relay/pub-sub layer exists, `/client` traffic for a session must reach the same
server instance as the agent WebSocket.

---

## Error Responses

All errors follow this format:

```json
{
  "error": {
    "code": "MACHINE_NOT_FOUND",
    "message": "Machine with id 'uuid' not found"
  }
}
```

**Common Error Codes:**
- `UNAUTHORIZED` — Invalid or missing JWT
- `FORBIDDEN` — User lacks permission
- `MACHINE_NOT_FOUND` — Machine doesn't exist or user lacks access
- `MACHINE_OFFLINE` — Agent is not connected
- `RATE_LIMITED` — Too many requests
- `INVALID_INPUT` — Request body validation failed
- `INTERNAL_ERROR` — Server error

---

## Rate Limits

- Authentication endpoints: 30 requests per minute per client address, or per
  /64 network for IPv6. When the request comes from a private, loopback or
  tailnet address, that peer is taken to be the reverse proxy and the client is
  the last entry in its `X-Forwarded-For` header. Run one proxy in front of the
  server, and do not publish the server's own port.
- API endpoints: 100 requests per minute per user
- WebSocket connections: 5 concurrent per user

---

## License
AGPL-3.0-or-later
