(() => {
  "use strict";

  const chat = document.getElementById("chat");
  const customCssEl = document.getElementById("custom-css");
  const byId = new Map();

  let maxMessages = 20;
  let fadeAfterSecs = 30;
  let queue = [];
  let rafScheduled = false;
  let reconnectDelay = 1000;
  let ws = null;

  function safeUrl(url) {
    if (typeof url !== "string") return null;
    if (url.startsWith("/assets/") || url.startsWith("https://") || url.startsWith("http://")) {
      return url;
    }
    return null;
  }

  function clearAll() {
    chat.replaceChildren();
    byId.clear();
  }

  function trimOverflow() {
    while (chat.children.length > maxMessages) {
      const first = chat.firstElementChild;
      if (!first) break;
      if (first.dataset.key) {
        byId.delete(first.dataset.key);
      }
      first.remove();
    }
  }

  function applyFadeState(el) {
    if (fadeAfterSecs != null) {
      el.classList.add("fading");
    } else {
      el.classList.remove("fading");
    }
  }

  chat.addEventListener("animationend", (ev) => {
    if (ev.animationName !== "row-fade") return;
    const row = ev.target.closest(".row");
    if (!row) return;
    if (row.dataset.key && byId.get(row.dataset.key) === row) {
      byId.delete(row.dataset.key);
    }
    row.remove();
  });

  function applyStyle(style) {
    const root = document.documentElement.style;
    if (style.font_family && style.font_family.trim().length > 0) {
      const escaped = style.font_family.trim().replace(/\\/g, "\\\\").replace(/"/g, '\\"');
      root.setProperty(
        "--font-family",
        '"' + escaped + '", system-ui, -apple-system, "Segoe UI", Roboto, sans-serif'
      );
    } else {
      root.setProperty("--font-family", 'system-ui, -apple-system, "Segoe UI", Roboto, sans-serif');
    }
    const fontSize = Number(style.font_size) || 18;
    const emoteScale = Number(style.emote_scale) || 1.5;
    const messageGap = Number.isFinite(Number(style.message_gap))
      ? Math.max(0, Number(style.message_gap))
      : 4;
    root.setProperty("--font-size", fontSize + "px");
    root.setProperty("--emote-h", (fontSize * emoteScale).toFixed(1) + "px");
    root.setProperty("--message-gap", messageGap + "px");
    root.setProperty("--text-color", style.text_color || "#ffffff");
    root.setProperty("--bg-color", style.bg_color || "rgba(0,0,0,0)");

    document.body.classList.toggle("outline", Boolean(style.name_outline));
    document.body.classList.toggle("no-badges", !style.show_badges);
    document.body.classList.toggle("no-platform", !style.show_platform_icon);
    document.body.classList.toggle("top-down", Boolean(style.newest_on_top));

    customCssEl.textContent = typeof style.custom_css === "string" ? style.custom_css : "";

    maxMessages = Math.max(1, Number(style.max_messages) || 20);
    trimOverflow();

    const nextFade = style.fade_after_secs == null ? null : Math.max(1, Number(style.fade_after_secs));
    const fadeChanged = nextFade !== fadeAfterSecs;
    fadeAfterSecs = nextFade;
    if (fadeAfterSecs != null) {
      root.setProperty("--fade-after", fadeAfterSecs + "s");
    }
    if (fadeChanged) {
      for (const el of chat.children) {
        applyFadeState(el);
      }
    }
  }

  function appendMessageContent(container, m) {
    if (m.reply) {
      const reply = document.createElement("div");
      reply.className = "reply";
      reply.textContent = "Replying to @" + m.reply.a + ": " + m.reply.t;
      container.appendChild(reply);
    }

    const pSrc = safeUrl(m.p_icon);
    if (pSrc) {
      const pImg = document.createElement("img");
      pImg.className = "platform";
      pImg.src = pSrc;
      pImg.alt = m.p || "";
      pImg.decoding = "async";
      container.appendChild(pImg);
    }

    if (Array.isArray(m.badges)) {
      for (const b of m.badges) {
        const bSrc = safeUrl(b.u);
        if (!bSrc) continue;
        const bImg = document.createElement("img");
        bImg.className = "badge";
        bImg.src = bSrc;
        bImg.alt = b.title || "";
        bImg.decoding = "async";
        container.appendChild(bImg);
      }
    }

    const user = document.createElement("span");
    user.className = "user";
    user.textContent = m.user ? m.user.n : "";
    if (m.user && m.user.paint_grad) {
      user.classList.add("paint");
      user.style.backgroundImage = m.user.paint_grad;
    } else if (m.user && m.user.c) {
      user.style.color = m.user.c;
    }
    container.appendChild(user);

    const sep = document.createElement("span");
    sep.className = "sep";
    sep.textContent = m.kind === "action" ? " " : ": ";
    container.appendChild(sep);

    const body = document.createElement("span");
    body.className = "body";
    if (m.kind === "action" && m.user && m.user.c && !(m.user.paint_grad)) {
      body.style.color = m.user.c;
    }

    if (Array.isArray(m.parts)) {
      for (const part of m.parts) {
        if (part.x === "t") {
          if (part.c) {
            const span = document.createElement("span");
            span.style.color = part.c;
            span.textContent = part.v;
            body.appendChild(span);
          } else {
            body.appendChild(document.createTextNode(part.v));
          }
        } else if (part.x === "e") {
          const eSrc = safeUrl(part.u);
          if (eSrc) {
            const img = document.createElement("img");
            img.className = "emote";
            img.src = eSrc;
            img.alt = part.n || "";
            img.decoding = "async";
            img.loading = "eager";
            body.appendChild(img);
          } else {
            body.appendChild(document.createTextNode(part.n || ""));
          }
        } else if (part.x === "g") {
          const gSrc = safeUrl(part.u);
          if (gSrc) {
            const img = document.createElement("img");
            img.className = "gif";
            img.src = gSrc;
            img.alt = "";
            img.decoding = "async";
            body.appendChild(img);
          }
        } else if (part.x === "m") {
          const span = document.createElement("span");
          span.className = "mention";
          span.textContent = "@" + part.v;
          body.appendChild(span);
        } else if (part.x === "l") {
          const span = document.createElement("span");
          span.className = "link";
          span.textContent = part.v || part.u || "";
          body.appendChild(span);
        }
      }
    }
    container.appendChild(body);
  }

  function buildMessageRow(m) {
    const row = document.createElement("div");
    row.className = "row";
    if (m.kind === "first" || m.kind === "highlight" || m.kind === "action") {
      row.classList.add(m.kind);
    }
    const key = m.p + ":" + m.id;
    row.dataset.key = key;
    row.dataset.p = m.p;
    row.dataset.login = m.user ? m.user.login : "";
    row.dataset.ts = String(m.ts || 0);
    appendMessageContent(row, m);
    applyFadeState(row);
    return row;
  }

  function buildEventRow(ev) {
    const row = document.createElement("div");
    row.className = "row event";
    const key = ev.p + ":" + ev.id;
    row.dataset.key = key;
    row.dataset.p = ev.p;
    row.dataset.ts = String(ev.ts || 0);
    if (ev.msg && ev.msg.user) {
      row.dataset.login = ev.msg.user.login;
    }
    if (ev.accent) {
      row.style.setProperty("--ev-accent", ev.accent);
    }

    const head = document.createElement("div");
    head.className = "event-text";
    const pSrc = safeUrl(ev.p_icon);
    if (pSrc) {
      const pImg = document.createElement("img");
      pImg.className = "platform";
      pImg.src = pSrc;
      pImg.alt = ev.p || "";
      pImg.decoding = "async";
      head.appendChild(pImg);
    }
    head.appendChild(document.createTextNode(ev.text || ""));
    row.appendChild(head);

    if (ev.msg) {
      const sub = document.createElement("div");
      sub.className = "event-submsg";
      appendMessageContent(sub, ev.msg);
      row.appendChild(sub);
    }

    applyFadeState(row);
    return row;
  }

  function flushQueue() {
    rafScheduled = false;
    if (queue.length === 0) return;
    const batch = queue;
    queue = [];

    const frag = document.createDocumentFragment();
    const appendFrag = () => {
      if (frag.childNodes.length > 0) {
        chat.appendChild(frag);
      }
    };

    for (const frame of batch) {
      switch (frame.t) {
        case "style":
          appendFrag();
          applyStyle(frame);
          break;
        case "reset":
          frag.replaceChildren();
          clearAll();
          break;
        case "msg": {
          const el = buildMessageRow(frame);
          const old = byId.get(el.dataset.key);
          if (old) old.remove();
          byId.set(el.dataset.key, el);
          frag.appendChild(el);
          break;
        }
        case "ev": {
          const el = buildEventRow(frame);
          const old = byId.get(el.dataset.key);
          if (old) old.remove();
          byId.set(el.dataset.key, el);
          frag.appendChild(el);
          break;
        }
        case "upd": {
          appendFrag();
          const key = frame.p + ":" + frame.id;
          const existing = byId.get(key);
          if (existing) {
            const next = buildMessageRow(frame);
            byId.set(key, next);
            existing.replaceWith(next);
          }
          break;
        }
        case "del": {
          appendFrag();
          const key = frame.p + ":" + frame.id;
          const existing = byId.get(key);
          if (existing) {
            byId.delete(key);
            existing.remove();
          }
          break;
        }
        case "ban": {
          appendFrag();
          const cutoff = Number(frame.cutoff) || 0;
          for (const el of Array.from(chat.children)) {
            if (
              el.dataset.p === frame.p &&
              el.dataset.login === frame.login &&
              Number(el.dataset.ts || 0) <= cutoff
            ) {
              if (el.dataset.key) byId.delete(el.dataset.key);
              el.remove();
            }
          }
          break;
        }
        case "clear": {
          appendFrag();
          for (const el of Array.from(chat.children)) {
            if (el.dataset.p === frame.p) {
              if (el.dataset.key) byId.delete(el.dataset.key);
              el.remove();
            }
          }
          break;
        }
      }
    }

    appendFrag();
    trimOverflow();
  }

  function scheduleFlush() {
    if (!rafScheduled) {
      rafScheduled = true;
      requestAnimationFrame(flushQueue);
    }
  }

  function connect() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const path = location.pathname.replace(/\/+$/, "") + "/ws";
    const url = proto + "//" + location.host + path;

    ws = new WebSocket(url);
    ws.addEventListener("open", () => {
      reconnectDelay = 1000;
      clearAll();
      queue = [];
    });

    ws.addEventListener("message", (ev) => {
      let data;
      try {
        data = JSON.parse(ev.data);
      } catch (_) {
        return;
      }
      if (Array.isArray(data)) {
        for (const item of data) queue.push(item);
      } else if (data && typeof data === "object") {
        queue.push(data);
      }
      scheduleFlush();
    });

    ws.addEventListener("close", () => {
      const wait = reconnectDelay;
      reconnectDelay = Math.min(5000, Math.round(reconnectDelay * 1.6));
      setTimeout(connect, wait);
    });

    ws.addEventListener("error", () => {
      try {
        ws.close();
      } catch (_) {}
    });
  }

  connect();
})();
