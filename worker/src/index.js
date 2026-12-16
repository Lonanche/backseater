// Kick OAuth token broker (Cloudflare Worker).
//
// Kick's OAuth requires a client *secret* for the token exchange, which must not
// ship in the desktop binary. This Worker holds the secret (as a Worker secret)
// and performs ONLY the two secret-requiring steps — exchanging an auth code and
// refreshing — on the desktop app's behalf. PKCE (`code_verifier`) is forwarded
// from the app, which is what proves the request is legitimate without exposing
// the secret to users.
//
// The app's anonymous Kick *reads* (channel/emotes/usercard/history) used to go
// through this Worker because Cloudflare 403s plain in-process Rust clients. They
// now run in-process via a browser-TLS-fingerprinting client (`wreq`), so the
// Worker is OAuth-only — it is NOT a general proxy.
//
// Security posture:
//   - Secret lives only in Worker env (`wrangler secret put KICK_CLIENT_SECRET`).
//   - Only `authorization_code` and `refresh_token` grants against Kick's fixed
//     token endpoint are allowed, plus a public `GET /kick/config` (client id).
//   - `redirect_uri` is fixed server-side so a caller can't redirect a code.
//   - POST for token/refresh (application/json only, max 8 KiB, no browser Origin);
//     GET for config; everything else is 403/404/405/413/415.
//   - Token responses set `Cache-Control: no-store` per RFC 6749 §5.1.
//   - Tokens/secrets are never logged.

const TOKEN_URL = "https://id.kick.com/oauth/token";
// Must match the redirect registered on the Kick app and used by the desktop app.
const REDIRECT_URI = "http://localhost:38275";
const MAX_BODY_BYTES = 8192;
const MAX_PARAM_LEN = 2048;

const SECURITY_HEADERS = {
  "cache-control": "no-store",
  pragma: "no-cache",
  "x-content-type-options": "nosniff",
};

export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    // The client_id is public (it appears in the browser authorize URL), so the
    // app fetches it from here to keep all Kick-app config in the Worker.
    if (request.method === "GET" && url.pathname === "/kick/config") {
      if (!env.KICK_CLIENT_ID) {
        return json({ error: "broker_misconfigured" }, 500);
      }
      return json({ client_id: env.KICK_CLIENT_ID });
    }

    if (request.method !== "POST") {
      return json({ error: "method_not_allowed" }, 405);
    }

    // Native desktop client never sends a browser Origin header; rejecting
    // browser origins blocks cross-site web-page POSTs.
    if (request.headers.has("origin")) {
      return json({ error: "forbidden_origin" }, 403);
    }

    if (url.pathname !== "/kick/token" && url.pathname !== "/kick/refresh") {
      return json({ error: "not_found" }, 404);
    }

    const ct = request.headers.get("content-type") || "";
    if (!ct.toLowerCase().includes("application/json")) {
      return json({ error: "unsupported_media_type" }, 415);
    }

    const parsed = await readJsonBody(request);
    if (parsed.error) {
      return json({ error: parsed.error }, parsed.status);
    }
    const params = parsed.value;

    if (url.pathname === "/kick/token") {
      const code = str(params.code);
      const codeVerifier = str(params.code_verifier);
      if (!code || !codeVerifier) {
        return json({ error: "missing_code_or_verifier" }, 400);
      }
      return exchange(env, {
        grant_type: "authorization_code",
        redirect_uri: REDIRECT_URI,
        code,
        code_verifier: codeVerifier,
      });
    }

    const refreshToken = str(params.refresh_token);
    if (!refreshToken) {
      return json({ error: "missing_refresh_token" }, 400);
    }
    return exchange(env, {
      grant_type: "refresh_token",
      refresh_token: refreshToken,
    });
  },
};

// Performs the token request to Kick with our client credentials added, and
// streams Kick's JSON response back. Only the fields we control are sent.
async function exchange(env, grantFields) {
  if (!env.KICK_CLIENT_ID || !env.KICK_CLIENT_SECRET) {
    return json({ error: "broker_misconfigured" }, 500);
  }

  const body = new URLSearchParams({
    client_id: env.KICK_CLIENT_ID,
    client_secret: env.KICK_CLIENT_SECRET,
    ...grantFields,
  });

  let resp;
  try {
    resp = await fetch(TOKEN_URL, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body,
      redirect: "manual",
      signal: AbortSignal.timeout(15_000),
    });
  } catch {
    return json({ error: "upstream_unreachable" }, 502);
  }

  if (resp.status >= 300 && resp.status < 400) {
    await resp.body?.cancel();
    return json({ error: "upstream_redirect", status: resp.status }, 502);
  }

  const upstreamCt = resp.headers.get("content-type") || "";
  if (!upstreamCt.toLowerCase().includes("application/json")) {
    await resp.body?.cancel();
    return json(
      { error: "upstream_non_json", status: resp.status },
      resp.status >= 500 ? 502 : 400,
    );
  }

  return new Response(resp.body, {
    status: resp.status,
    headers: {
      "content-type": "application/json",
      ...SECURITY_HEADERS,
    },
  });
}

// Reads a bounded JSON object body (rejects > 8 KiB, invalid JSON, null, arrays).
async function readJsonBody(request) {
  const cl = Number(request.headers.get("content-length"));
  if (Number.isFinite(cl) && cl > MAX_BODY_BYTES) {
    return { error: "payload_too_large", status: 413 };
  }
  if (!request.body) {
    return { error: "invalid_body", status: 400 };
  }

  let raw;
  try {
    const reader = request.body.getReader();
    const chunks = [];
    let totalBytes = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > MAX_BODY_BYTES) {
        await reader.cancel();
        return { error: "payload_too_large", status: 413 };
      }
      chunks.push(value);
    }
    const merged = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
      merged.set(chunk, offset);
      offset += chunk.byteLength;
    }
    raw = new TextDecoder().decode(merged);
  } catch {
    return { error: "invalid_body", status: 400 };
  }

  let value;
  try {
    value = JSON.parse(raw);
  } catch {
    return { error: "invalid_body", status: 400 };
  }

  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return { error: "invalid_body", status: 400 };
  }
  return { value };
}

function str(v) {
  return typeof v === "string" && v.length > 0 && v.length <= MAX_PARAM_LEN
    ? v
    : null;
}

function json(obj, status = 200) {
  return new Response(JSON.stringify(obj), {
    status,
    headers: {
      "content-type": "application/json",
      ...SECURITY_HEADERS,
    },
  });
}
