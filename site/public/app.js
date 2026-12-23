(() => {
  'use strict';

  // ── Site-wide theme toggle (Dark default, Light optional) ─────────────────
  const root = document.documentElement;
  const siteToggle = document.getElementById('site-theme-toggle');
  if (siteToggle) {
    siteToggle.addEventListener('click', () => {
      const next = root.getAttribute('data-theme') === 'light' ? 'dark' : 'light';
      root.setAttribute('data-theme', next);
    });
  }

  // ── Interactive Backseater Desktop Window Preview ─────────────────────────
  const appWin = document.getElementById('app-window');
  const chatLog = document.getElementById('chat-log');
  const splitChatLog = document.getElementById('split-chat-log');
  const activityWrap = document.getElementById('app-activity-wrap');
  const activityCardSlot = document.getElementById('activity-card-slot');
  const activityCard = document.getElementById('activity-card');
  const statusbar = document.getElementById('app-statusbar');
  const pinOverlay = document.getElementById('pin-overlay');
  const pinBanner = document.getElementById('app-pin-banner');
  const pinClose = document.getElementById('pin-close');
  const pinUnpinBtn = document.getElementById('pin-unpin-btn');
  const pinRestoreChip = document.getElementById('pin-restore-chip');
  const pausePill = document.getElementById('pause-pill');
  const logPane = document.getElementById('app-log-pane');
  const streamerBanner = document.getElementById('streamer-banner');
  const streamerOff = document.getElementById('streamer-banner-off');
  const streamerDismiss = document.getElementById('streamer-banner-dismiss');
  const tabMentions = document.getElementById('tab-mentions');

  const appGrid = document.getElementById('app-grid');
  const panelPool = document.getElementById('panel-pool');
  const panelCells = {
    chat: document.getElementById('cell-chat'),
    split: document.getElementById('cell-split'),
    events: document.getElementById('cell-events'),
  };
  const chatPanelHdr = document.getElementById('chat-panel-hdr');
  const chatFilterSummary = document.getElementById('chat-filter-summary');
  const splitFilterSummary = document.getElementById('split-filter-summary');
  const activeFilterBar = document.getElementById('active-filter-bar');
  const activeFilterText = document.getElementById('active-filter-text');
  const activeFilterClear = document.getElementById('active-filter-clear');
  const composerFilterBtn = document.getElementById('composer-filter-btn');
  const filterPopup = document.getElementById('filter-popup');

  const toggleEvents = document.getElementById('toggle-events');
  const toggleSplit = document.getElementById('toggle-split');
  const toggleMod = document.getElementById('toggle-mod');
  const toggleStreamer = document.getElementById('toggle-streamer');
  const toggleLive = document.getElementById('toggle-live');
  const composerSplitBtn = document.getElementById('composer-split-btn');

  const replyBarWrap = document.getElementById('reply-bar-wrap');
  const replyBarUser = document.getElementById('reply-bar-user');
  const replyBarText = document.getElementById('reply-bar-text');
  const replyBarClose = document.getElementById('reply-bar-close');

  const giftExpandBtn = document.getElementById('gift-expand-btn');
  const giftRecipients = document.getElementById('gift-recipients');

  const usercard = document.getElementById('usercard-popover');
  const ucWinTitle = document.getElementById('uc-win-title');
  const ucBody = document.getElementById('uc-body');
  const ucClose = document.getElementById('uc-close');

  const composer = document.getElementById('app-composer');
  const composerInput = document.getElementById('composer-input');
  const sendTargetBtn = document.getElementById('send-target');
  const sendTargetIcon = document.getElementById('send-target-icon');
  const sendTargetIcon2 = document.getElementById('send-target-icon-2');

  if (!appWin || !chatLog) return;

  const PLATFORMS = {
    twitch: { label: 'Twitch', icon: '/assets/twitch.png', color: '#9146ff' },
    kick: { label: 'Kick', icon: '/assets/kick.png', color: '#53fc18' },
    youtube: { label: 'YouTube', icon: '/assets/youtube.png', color: '#ff3b30' },
    tiktok: { label: 'TikTok', icon: '/assets/tiktok.svg', color: '#25f4ee' },
  };

  // Real official Twitch default badges + real Kick badges + clean YouTube member badge
  function renderBadge(platform, kind) {
    if (platform === 'twitch') {
      const map = {
        broadcaster: ['/assets/badges/twitch-broadcaster.png', 'Broadcaster'],
        mod: ['/assets/badges/twitch-moderator.png', 'Moderator'],
        vip: ['/assets/badges/twitch-vip.png', 'VIP'],
        sub: ['/assets/badges/twitch-subscriber.png', 'Subscriber'],
      };
      const entry = map[kind];
      if (entry) {
        return `<img class="c-badge-img" src="${entry[0]}" alt="${entry[1]}" title="${entry[1]}" width="16" height="16" />`;
      }
    }
    if (platform === 'kick') {
      const map = {
        broadcaster: ['/assets/badges/kick-broadcaster.webp', 'Broadcaster'],
        mod: ['/assets/badges/kick-mod.webp', 'Moderator'],
        vip: ['/assets/badges/kick-vip.webp', 'VIP'],
        sub: ['/assets/badges/kick-sub.webp', 'Subscriber'],
        verified: ['/assets/badges/kick-verified.webp', 'Verified'],
      };
      const entry = map[kind];
      if (entry) {
        return `<img class="c-badge-img" src="${entry[0]}" alt="${entry[1]}" title="${entry[1]}" width="16" height="16" />`;
      }
    }
    if (kind === 'member') {
      return '<span class="c-badge member" title="Channel Member">★</span>';
    }
    return '';
  }

  // Real 7TV global emotes (including animated WEBPs)
  function emoteImg(name) {
    return `<img class="c-emote-img" src="/assets/emotes/${name}.webp" alt="${name}" title="${name} (7TV)" />`;
  }

  const MOD_SVG = {
    delete:
      '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14H6L5 6"/></svg>',
    ban:
      '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><line x1="5.6" y1="5.6" x2="18.4" y2="18.4"/></svg>',
    timeout:
      '<svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><polyline points="12 7 12 12 15 14"/></svg>',
    pin:
      '<svg viewBox="0 0 24 24" width="11" height="11" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>',
  };

  // Rich per-user profile data for the native Usercard (matches usercard.rs)
  const USER_PROFILES = {
    mod_alex: {
      id: '19482011',
      created: '2018-04-12',
      followingSince: '2021-09-03',
      subLine: '★ Tier 1 - Subscribed for 36 months',
      isMod: true,
      avatarGrad: 'linear-gradient(135deg, #22c55e, #0f766e)',
    },
    pixel_fox: {
      id: '882104',
      followingSince: '2024-02-17',
      subLine: '★ Subscribed for 9 months',
      avatarGrad: 'linear-gradient(135deg, #53fc18, #15803d)',
    },
    mira_k: {
      id: '48291042',
      created: '2020-11-08',
      followingSince: '2023-08-19',
      subLine: '★ Tier 1 - Subscribed for 18 months',
      avatarGrad: 'linear-gradient(135deg, #ff7eb3, #7b4dff)',
    },
    MiloTech: {
      id: 'UC9xK2mN8pQ1vR4sT',
      unavailable: 'Account details aren\'t available yet',
      avatarGrad: 'linear-gradient(135deg, #ff7f50, #dc2626)',
    },
    kairo_99: {
      id: '1492038',
      followingSince: null,
      subLine: 'Not subscribed',
      avatarGrad: 'linear-gradient(135deg, #3ecfb2, #0284c7)',
    },
    '@sara.live': {
      id: '',
      unavailable: 'Account details aren\'t available yet',
      avatarGrad: 'linear-gradient(135deg, #25f4ee, #fe2c55)',
    },
    new_acct_44: {
      id: '902817465',
      created: '2026-12-21',
      followingSince: null,
      subLine: 'Not subscribed',
      avatarGrad: 'linear-gradient(135deg, #e8946a, #b91c1c)',
    },
    trausi: {
      id: '10482910',
      created: '2015-06-22',
      followingSince: null,
      subLine: 'Channel Broadcaster',
      isBroadcaster: true,
      avatarGrad: 'linear-gradient(135deg, #a06bff, #5250ff)',
    },
  };

  const defaultFilter = () => ({
    onlyBroadcaster: false,
    onlyModerators: false,
    onlyVips: false,
    onlySubscribers: false,
    onlyMentions: false,
    hideEmoteOnly: false,
    hideBots: false,
    hideEvents: false,
  });

  const isCompactViewport = window.matchMedia('(max-width: 680px)').matches;

  const state = {
    tab: 'main',
    appTheme: 'dark',
    layout: isCompactViewport
      ? [{ share: 1, panels: [{ kind: 'chat', share: 1 }] }]
      : [
          { share: 0.62, panels: [{ kind: 'chat', share: 1 }] },
          { share: 0.38, panels: [{ kind: 'events', share: 1 }] },
        ],
    filters: {
      primary: defaultFilter(),
      split: { ...defaultFilter(), onlyModerators: true, onlyVips: true },
    },
    openFilterPane: null, // 'primary' | 'split' | null
    mod: !isCompactViewport,
    streamer: false,
    streamerBannerDismissed: false,
    live: true,
    paused: false,
    activeActivity: isCompactViewport ? null : 'poll',
    pollVoted: null,
    pollVotes: [62, 27, 11],
    pinCollapsed: isCompactViewport,
    pinRemoved: false,
    automodState: 'pending',
    sendTarget: 'twitch',
    replyingTo: null,
    avatarRevealed: false,
    blockedUsers: new Set(),
    currentCardUser: null,
    viewerCounts: { twitch: 4218, kick: 1840, youtube: 912, tiktok: 364 },
  };

  const TAB_MESSAGES = {
    main: [
      {
        id: 'm1',
        platform: 'twitch',
        time: '14:20',
        badges: ['mod', 'sub'],
        user: 'mod_alex',
        color: '#57d98a',
        text: `Welcome in everyone! Drops are live on Twitch and !bracket is pinned above ${emoteImg('peepoHappy')}`,
      },
      {
        id: 'm2',
        platform: 'kick',
        time: '14:20',
        badges: ['vip', 'sub'],
        user: 'pixel_fox',
        color: '#53fc18',
        text: `That pistol round eco win was actually unreal ${emoteImg('Clap')}`,
      },
      {
        id: 'm3',
        platform: 'twitch',
        time: '14:21',
        badges: ['vip', 'sub'],
        user: 'mira_k',
        paint: 'linear-gradient(90deg, #ff7eb3, #a06bff, #58a6ff)',
        color: '#c4b5fd',
        reply: { to: 'pixel_fox', text: 'That pistol round eco win was actually unreal' },
        text: `Wait until you see the replay — 1 HP clutch through the smoke ${emoteImg('EZ')}${emoteImg('Clap')}`,
      },
      {
        id: 'm4',
        type: 'event',
        kind: 'sub',
        platform: 'twitch',
        time: '14:21',
        header: 'kaizen_gg is gifting 10 Tier 1 Subs to the community!',
      },
      {
        id: 'm5',
        platform: 'youtube',
        time: '14:21',
        badges: ['member'],
        user: 'MiloTech',
        color: '#ff7f50',
        mention: true,
        text: '<span class="c-mention">@trausi</span> audio mix sounds super crisp today 🙌 what mic EQ are you using?',
      },
      {
        id: 'm6',
        platform: 'kick',
        time: '14:22',
        badges: [],
        user: 'kairo_99',
        color: '#3ecfb2',
        first: true,
        text: `First time catching the stream live! Love seeing all four chats moving together ${emoteImg('FeelsStrongMan')}`,
      },
      {
        id: 'm7',
        type: 'donation',
        provider: 'StreamElements',
        time: '14:22',
        user: 'nova_plays',
        amount: '$15.00',
        text: 'That clutch on B site was actually insane, GG! 🔥',
      },
      {
        id: 'm7b',
        platform: 'twitch',
        time: '14:22',
        badges: ['sub'],
        user: 'StreamElements',
        isBot: true,
        color: '#8b949e',
        text: 'Check out the Discord at discord.gg/trausi',
      },
      {
        id: 'm7c',
        platform: 'twitch',
        time: '14:22',
        badges: ['sub'],
        user: 'hype_fan',
        emoteOnly: true,
        color: '#58a6ff',
        text: `${emoteImg('EZ')}${emoteImg('Clap')}`,
      },
      {
        id: 'm8',
        platform: 'tiktok',
        time: '14:22',
        badges: [],
        user: '@sara.live',
        color: '#25f4ee',
        text: 'Found this on FYP and stayed for the tournament run 🔥🎉',
      },
      {
        id: 'm9',
        type: 'automod',
        platform: 'twitch',
        time: '14:23',
        user: 'tilted_viewer',
        reason: 'aggression',
        color: '#e8b366',
        text: 'what is this matchmaking honestly feels rigged lol',
      },
      {
        id: 'm10',
        platform: 'twitch',
        time: '14:23',
        badges: [],
        user: 'new_acct_44',
        color: '#e8946a',
        suspicious: 'MONITORED · likely ban evader',
        text: 'hey everyone what did I miss?',
      },
    ],
    costream: [
      {
        id: 'c1',
        platform: 'twitch',
        time: '14:18',
        sharedFrom: 'vex_live',
        badges: ['sub'],
        user: 'dante_r',
        color: '#58a6ff',
        text: `Coming over from Shared Chat — this duo lobby is chaos ${emoteImg('PartyParrot')}`,
      },
      {
        id: 'c2',
        platform: 'twitch',
        time: '14:19',
        badges: ['mod'],
        user: 'mod_alex',
        color: '#57d98a',
        text: 'Shared Chat badges show each chatter’s badges from their home channel automatically.',
      },
      {
        id: 'c3',
        platform: 'youtube',
        time: '14:20',
        badges: ['member'],
        user: 'AriaStreams',
        color: '#ff69b4',
        text: 'Both POVs synced up nicely! <a class="c-link" href="#preview">youtu.be/dQw4w9WgXcQ</a>',
        preview: { title: 'Grand Finals Map 3 Highlights — 1v4 Clutch', meta: 'YouTube · 4:18 · 84K views' },
      },
      {
        id: 'c4',
        platform: 'kick',
        time: '14:21',
        badges: ['verified'],
        user: 'drax_tv',
        color: '#53fc18',
        text: `Just hosted over with 142 viewers, good luck in finals! ${emoteImg('Clap')}`,
      },
    ],
    mentions: [
      {
        id: 'mn1',
        platform: 'youtube',
        channelTag: '#Main Stream',
        time: '14:21',
        badges: ['member'],
        user: 'MiloTech',
        color: '#ff7f50',
        mention: true,
        text: '<span class="c-mention">@trausi</span> audio mix sounds super crisp today 🙌 what mic EQ are you using?',
      },
      {
        id: 'mn2',
        platform: 'twitch',
        channelTag: '#Co-Stream',
        time: '14:16',
        badges: ['vip'],
        user: 'vex_live',
        color: '#a06bff',
        mention: true,
        text: '<span class="c-mention">@trausi</span> ready to queue map 2 whenever you are!',
      },
      {
        id: 'mn3',
        platform: 'kick',
        channelTag: '#Main Stream',
        time: '14:09',
        badges: ['vip', 'sub'],
        user: 'pixel_fox',
        color: '#53fc18',
        mention: true,
        text: 'Shoutout <span class="c-mention">@trausi</span> for finally fixing the OBS overlay font spacing 🔥',
      },
    ],
    whispers: [
      {
        id: 'w1',
        type: 'whisper',
        time: '14:14',
        from: 'vex_live',
        to: 'you',
        color: '#a06bff',
        text: 'Yo! Starting Shared Chat invite in 30 seconds, accept when ready.',
      },
      {
        id: 'w2',
        type: 'whisper',
        time: '14:15',
        from: 'you',
        to: 'vex_live',
        color: '#57d98a',
        text: 'Got it, both Twitch and Kick chats are merged on my side — send it!',
      },
      {
        id: 'w3',
        type: 'whisper',
        time: '14:19',
        from: 'mod_alex',
        to: 'you',
        color: '#58a6ff',
        text: 'AutoMod caught a spam link, handled it cleanly. Viewer total just passed 7.3k!',
      },
    ],
  };

  const LIVE_POOL = [
    { platform: 'twitch', badges: ['sub'], user: 'riven_x', color: '#58a6ff', text: `That clutch was actually insane, run it back! ${emoteImg('PepePls')}` },
    { platform: 'kick', badges: ['mod'], user: 'zesty_k', color: '#53fc18', text: `Hold that angle!! Nice shot! ${emoteImg('EZ')}` },
    { platform: 'youtube', badges: ['member'], user: 'DevKieran', color: '#f2b84a', text: 'Watching from YouTube — stream looks super crisp today! 👏' },
    { platform: 'tiktok', badges: [], user: '@nina.gg', color: '#25f4ee', text: 'How are you reading TikTok and Twitch in the same box?! 🤯' },
    { platform: 'twitch', badges: ['vip', 'sub'], user: 'mira_k', paint: 'linear-gradient(90deg, #ff7eb3, #a06bff, #58a6ff)', color: '#c4b5fd', text: `Vote Ascent in the poll chat, trust the script ${emoteImg('PartyParrot')}` },
    { platform: 'kick', badges: ['sub'], user: 'cobalt_9', color: '#ff7f50', text: `GGs what a round! ${emoteImg('Clap')}` },
  ];

  let liveIdx = 0;
  let demoMinute = 23;

  function escapeHtml(str) {
    return str
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function stripTags(html) {
    return html.replace(/<img[^>]*alt="([^"]*)"[^>]*>/g, '$1').replace(/<[^>]*>/g, '');
  }

  function nextDemoHHMM() {
    demoMinute += 1;
    const h = (14 + Math.floor(demoMinute / 60)) % 24;
    const m = demoMinute % 60;
    return `${String(h).padStart(2, '0')}:${String(m).padStart(2, '0')}`;
  }

  function renderModStrip(msg) {
    if (!state.mod || state.tab === 'whispers') return '';
    const isModdable = msg.platform === 'twitch' || msg.platform === 'kick' || msg.platform === 'youtube';
    const ghost = !isModdable ? ' ghost' : '';
    return `
      <span class="mod-strip${ghost}" aria-label="Quick moderation">
        <button type="button" class="mod-btn" data-mod="delete" data-id="${msg.id}" title="Delete message">${MOD_SVG.delete}</button>
        <button type="button" class="mod-btn" data-mod="ban" data-id="${msg.id}" title="Ban user">${MOD_SVG.ban}</button>
        <button type="button" class="mod-btn" data-mod="timeout" data-id="${msg.id}" title="Timeout 10m">${MOD_SVG.timeout}</button>
      </span>
    `;
  }

  function renderMessageRow(msg, opts = {}) {
    if (msg.type === 'event') {
      const subHtml = msg.submsg
        ? `<div class="ev-submsg">
            <img class="plat-icon" src="${(PLATFORMS[msg.submsg.platform] || PLATFORMS.twitch).icon}" alt="" width="14" height="14" />
            <span class="c-time">${msg.submsg.time}</span>
            <strong style="color:${msg.submsg.color}">${escapeHtml(msg.submsg.user)}:</strong>
            <span>${escapeHtml(msg.submsg.text)}</span>
          </div>`
        : '';
      return `
        <div class="chat-row row-event" data-id="${msg.id}">
          <div class="ev-header">${escapeHtml(msg.header)}</div>
          ${subHtml}
        </div>
      `;
    }

    if (msg.type === 'donation') {
      return `
        <div class="chat-row row-donation" data-id="${msg.id}">
          <div class="ev-header">
            <span class="don-badge">SE</span>
            <strong>${escapeHtml(msg.user)}</strong>
            <span class="ev-muted">donated</span>
            <span class="don-amount">${escapeHtml(msg.amount)}</span>
            <span class="ev-muted">via ${escapeHtml(msg.provider)}</span>
          </div>
          <div class="ev-submsg">${escapeHtml(msg.text)}</div>
        </div>
      `;
    }

    if (msg.type === 'automod') {
      if (!state.mod) return '';
      let actionsHtml = `
        <button type="button" class="am-btn allow" data-am="allow">✔ Allow</button>
        <button type="button" class="am-btn deny" data-am="deny">✖ Deny</button>
      `;
      if (state.automodState === 'allowed') {
        actionsHtml = '<span class="am-resolved allow">✔ allowed by trausi</span>';
      } else if (state.automodState === 'denied') {
        actionsHtml = '<span class="am-resolved deny">✖ denied by trausi</span>';
      }
      const reason = msg.reason || 'profanity';
      return `
        <div class="chat-row row-automod" data-id="${msg.id}">
          <div class="automod-hdr">
            <span>⛨ AutoMod held a message from </span><button type="button" class="automod-user c-user" data-user="${escapeHtml(msg.user)}" data-platform="twitch" data-color="${msg.color || '#e8b366'}">${escapeHtml(msg.user)}</button><span> (${escapeHtml(reason)}):</span>
          </div>
          <div class="automod-body">${escapeHtml(msg.text)}</div>
          <div class="automod-actions">${actionsHtml}</div>
        </div>
      `;
    }

    if (msg.type === 'notice') {
      return `<div class="chat-row row-notice" data-id="${msg.id}">${msg.text}</div>`;
    }

    if (msg.type === 'whisper') {
      return `
        <div class="chat-row row-whisper" data-id="${msg.id}">
          <span class="c-time">${msg.time}</span>
          <strong style="color:${msg.color}">${escapeHtml(msg.from)}</strong>
          <span class="whisper-arrow">→</span>
          <strong>${escapeHtml(msg.to)}:</strong>
          <span class="c-body">${escapeHtml(msg.text)}</span>
        </div>
      `;
    }

    const classes = ['chat-row'];
    let cornerPill = '';
    if (msg.suspicious && state.mod && !opts.plain) {
      classes.push('row-suspicious');
      cornerPill = `<span class="corner-pill suspicious">${escapeHtml(msg.suspicious)}</span>`;
    } else if (msg.mention && !opts.plain) {
      classes.push('row-mention');
    } else if (msg.first && !opts.plain) {
      classes.push('row-first');
      cornerPill = '<span class="corner-pill first">First message</span>';
    }
    if (msg.struck) classes.push('row-struck');

    const plat = PLATFORMS[msg.platform] || PLATFORMS.twitch;
    const badgesHtml = (msg.badges || []).map((b) => renderBadge(msg.platform, b)).join('');
    const sharedHtml = msg.sharedFrom
      ? `<span class="shared-avatar" title="Sent from ${escapeHtml(msg.sharedFrom)}'s chat">${escapeHtml(msg.sharedFrom[0].toUpperCase())}</span>`
      : '';
    const channelTag = msg.channelTag ? `<span class="channel-tag">${escapeHtml(msg.channelTag)}</span>` : '';
    const nameStyle = msg.paint
      ? `background:${msg.paint};-webkit-background-clip:text;background-clip:text;color:transparent;`
      : `color:${msg.color || '#a06bff'};`;

    const replyHtml = msg.reply && !opts.plain
      ? `<div class="reply-ctx">↪ replying to @${escapeHtml(msg.reply.to)}: ${escapeHtml(msg.reply.text)}</div>`
      : '';

    const previewHtml = msg.preview && !opts.plain
      ? `<div class="link-preview-inline"><strong>${escapeHtml(msg.preview.title)}</strong><span>${escapeHtml(msg.preview.meta)}</span></div>`
      : '';

    const canHoverActions =
      !opts.compact && !opts.plain && (msg.platform === 'twitch' || msg.platform === 'kick') && state.tab !== 'mentions';
    const hoverHtml = canHoverActions
      ? `<div class="row-hover-pill">
          ${msg.platform === 'twitch' && state.mod ? `<button type="button" class="hover-chip" data-hover-pin="${msg.id}" title="Pin message">${MOD_SVG.pin}</button>` : ''}
          <button type="button" class="hover-chip" data-hover-reply="${msg.id}" title="Reply">↩ reply</button>
        </div>`
      : '';

    const userEl = opts.plain
      ? `<span class="c-user-plain" style="${nameStyle}">${escapeHtml(msg.user)}:</span>`
      : `<button type="button" class="c-user" style="${nameStyle}" data-user="${escapeHtml(msg.user)}" data-platform="${msg.platform}" data-color="${msg.color || '#a06bff'}">${escapeHtml(msg.user)}:</button>`;

    return `
      <div class="${classes.join(' ')}" data-id="${msg.id}">
        ${replyHtml}
        <div class="row-flex">
          <div class="row-main">
            ${opts.compact || opts.plain ? '' : renderModStrip(msg)}
            ${channelTag}
            <img class="plat-icon" src="${plat.icon}" alt="${plat.label}" width="14" height="14" />
            <span class="c-time">${msg.time}</span>
            ${sharedHtml}
            ${badgesHtml}
            ${userEl}
            <span class="c-body">${msg.text}</span>
          </div>
          ${cornerPill}
        </div>
        ${previewHtml}
        ${hoverHtml}
      </div>
    `;
  }

  // ── ChatFilter logic (matches crates/core/src/chat_filter.rs) ─────────────
  function filterSummary(f) {
    const parts = [];
    if (f.onlyBroadcaster) parts.push('Broadcaster');
    if (f.onlyModerators) parts.push('Mods');
    if (f.onlyVips) parts.push('VIPs');
    if (f.onlySubscribers) parts.push('Subs');
    if (f.onlyMentions) parts.push('Mentions');
    if (f.hideEmoteOnly) parts.push('No emote-only');
    if (f.hideBots) parts.push('No bots');
    if (f.hideEvents) parts.push('No events');
    return parts.length ? parts.join(', ') : null;
  }

  function isFilterActive(f) {
    return filterSummary(f) !== null;
  }

  function matchesFilter(msg, f) {
    if (!isFilterActive(f)) return true;
    const isEventOrNotice = msg.type === 'event' || msg.type === 'donation' || msg.type === 'notice';
    if (isEventOrNotice) return !f.hideEvents;
    if (msg.type) return true; // automod / whisper
    if (f.hideBots && msg.isBot) return false;
    if (f.hideEmoteOnly && msg.emoteOnly) return false;

    const hasInclude =
      f.onlyBroadcaster || f.onlyModerators || f.onlyVips || f.onlySubscribers || f.onlyMentions;
    if (hasInclude) {
      const b = msg.badges || [];
      const match =
        (f.onlyMentions && Boolean(msg.mention)) ||
        (f.onlyBroadcaster && b.includes('broadcaster')) ||
        (f.onlyModerators && b.includes('mod')) ||
        (f.onlyVips && b.includes('vip')) ||
        (f.onlySubscribers && (b.includes('sub') || b.includes('member')));
      if (!match) return false;
    }
    return true;
  }

  // ── 2D Layout Grid Engine (exact port of crates/app/src/tabs.rs::move_panel)
  function layoutContains(kind) {
    return state.layout.some((col) => col.panels.some((p) => p.kind === kind));
  }

  function layoutPosition(kind) {
    for (let ci = 0; ci < state.layout.length; ci++) {
      const ri = state.layout[ci].panels.findIndex((p) => p.kind === kind);
      if (ri !== -1) return [ci, ri];
    }
    return null;
  }

  function sanitizeLayout() {
    const seen = new Set();
    state.layout.forEach((col) => {
      col.panels = col.panels.filter((p) => {
        if (seen.has(p.kind)) return false;
        seen.add(p.kind);
        return true;
      });
    });
    state.layout = state.layout.filter((c) => c.panels.length > 0);
    if (state.layout.length === 0 || !seen.has('chat')) {
      state.layout = [{ share: 1, panels: [{ kind: 'chat', share: 1 }] }];
    }
    const minShare = 0.18;
    const totalCol = state.layout.reduce((s, c) => s + Math.max(c.share, minShare), 0);
    state.layout.forEach((col) => {
      col.share = Math.max(col.share, minShare) / totalCol;
      const totalRow = col.panels.reduce((s, p) => s + Math.max(p.share, minShare), 0);
      col.panels.forEach((p) => {
        p.share = Math.max(p.share, minShare) / totalRow;
      });
    });
  }

  function setPanelEnabled(kind, enabled) {
    if (kind === 'chat') return;
    const has = layoutContains(kind);
    if (enabled && !has) {
      const share = kind === 'events' ? 0.34 : 0.4;
      state.layout.forEach((c) => { c.share *= 1 - share; });
      if (kind === 'split' && layoutContains('events')) {
        // Place Split Chat between Chat and Events by default
        const evIdx = state.layout.findIndex((c) => c.panels.some((p) => p.kind === 'events'));
        state.layout.splice(Math.max(1, evIdx), 0, { share, panels: [{ kind, share: 1 }] });
      } else {
        state.layout.push({ share, panels: [{ kind, share: 1 }] });
      }
      sanitizeLayout();
    } else if (!enabled && has) {
      state.layout.forEach((col) => {
        col.panels = col.panels.filter((p) => p.kind !== kind);
      });
      sanitizeLayout();
    }
  }

  function movePanel(kind, dir) {
    const pos = layoutPosition(kind);
    if (!pos) return;
    const [ci, ri] = pos;
    if (dir === 'up' && ri > 0) {
      const panels = state.layout[ci].panels;
      [panels[ri], panels[ri - 1]] = [panels[ri - 1], panels[ri]];
    } else if (dir === 'down' && ri + 1 < state.layout[ci].panels.length) {
      const panels = state.layout[ci].panels;
      [panels[ri], panels[ri + 1]] = [panels[ri + 1], panels[ri]];
    } else if (dir === 'left' || dir === 'right') {
      const last = state.layout.length - 1;
      const dest =
        dir === 'left' && ci > 0 ? ci - 1 : dir === 'right' && ci < last ? ci + 1 : null;
      if (dest === null && state.layout[ci].panels.length <= 1) {
        return; // Alone at the edge: no-op
      }
      const [panel] = state.layout[ci].panels.splice(ri, 1);
      if (dest !== null) {
        const col = state.layout[dest];
        const at = Math.min(ri, col.panels.length);
        col.panels.splice(at, 0, { kind: panel.kind, share: 1 / (col.panels.length + 1) });
      } else {
        const share = state.layout[ci].share / 2;
        state.layout[ci].share -= share;
        const newCol = { share, panels: [{ kind: panel.kind, share: 1 }] };
        if (dir === 'left') state.layout.unshift(newCol);
        else state.layout.push(newCol);
      }
    }
    sanitizeLayout();
    syncToggles();
  }

  function renderFilterPopup() {
    if (!filterPopup) return;
    const pane = state.openFilterPane;
    if (!pane) {
      filterPopup.hidden = true;
      return;
    }
    const f = state.filters[pane];
    const active = isFilterActive(f);
    const title = pane === 'primary' ? 'Chat filters' : 'Chat 2 filters';
    const check = (key, label) => `
      <label class="fp-check">
        <input type="checkbox" data-fp-key="${key}" ${f[key] ? 'checked' : ''} />
        <span>${label}</span>
      </label>
    `;
    filterPopup.innerHTML = `
      <div class="fp-head">
        <strong>${title}</strong>
        ${active ? '<button type="button" class="fp-reset" data-fp-reset="true">Reset</button>' : ''}
      </div>
      <div class="fp-sec-head">
        <div class="fp-sec-title">Show only</div>
        <div class="fp-sec-sub">Leave all unchecked to show all</div>
      </div>
      <div class="fp-list">
        ${check('onlyBroadcaster', 'Broadcaster')}
        ${check('onlyModerators', 'Moderators')}
        ${check('onlyVips', 'VIPs')}
        ${check('onlySubscribers', 'Subscribers')}
        ${check('onlyMentions', 'Mentions (this chat)')}
      </div>
      <div class="fp-divider"></div>
      <div class="fp-sec-title">Hide</div>
      <div class="fp-list">
        ${check('hideEmoteOnly', 'Emote-only messages')}
        ${check('hideBots', 'Bot messages')}
        ${check('hideEvents', 'Events & notices')}
      </div>
    `;
    filterPopup.hidden = false;
  }

  function renderChatLog() {
    const list = TAB_MESSAGES[state.tab] || [];
    const isChatTab = state.tab === 'main' || state.tab === 'costream';
    const primaryFiltered = isChatTab
      ? list.filter((m) => matchesFilter(m, state.filters.primary))
      : list;
    chatLog.innerHTML = primaryFiltered.length
      ? primaryFiltered.map((m) => renderMessageRow(m)).join('')
      : '<div class="chat-empty">No messages match the current chat filter.</div>';
    if (!state.paused) {
      chatLog.scrollTop = chatLog.scrollHeight;
    }

    if (splitChatLog && layoutContains('split') && isChatTab) {
      const splitFiltered = list.filter((m) => matchesFilter(m, state.filters.split));
      splitChatLog.innerHTML = splitFiltered.length
        ? splitFiltered.map((m) => renderMessageRow(m, { compact: true })).join('')
        : '<div class="chat-empty">No messages match the current Chat 2 filter.</div>';
      splitChatLog.scrollTop = splitChatLog.scrollHeight;
    }

    // Update filter summaries & icon tints
    const primarySum = filterSummary(state.filters.primary);
    const splitSum = filterSummary(state.filters.split);
    const singlePanel =
      !isChatTab || (state.layout.length === 1 && state.layout[0].panels.length === 1);

    if (chatFilterSummary) {
      chatFilterSummary.hidden = !primarySum;
      if (primarySum) chatFilterSummary.textContent = `· ${primarySum}`;
    }
    if (splitFilterSummary) {
      splitFilterSummary.hidden = !splitSum;
      if (splitSum) splitFilterSummary.textContent = `· ${splitSum}`;
    }
    if (activeFilterBar && activeFilterText) {
      activeFilterBar.hidden = !(isChatTab && singlePanel && primarySum);
      if (primarySum) activeFilterText.textContent = `Filtered: ${primarySum}`;
    }
    document.querySelectorAll('[data-open-filter="primary"]').forEach((el) => {
      el.classList.toggle('active', Boolean(primarySum));
    });
    document.querySelectorAll('[data-open-filter="split"]').forEach((el) => {
      el.classList.toggle('active', Boolean(splitSum));
    });

    if (state.currentCardUser && usercard && !usercard.hidden) {
      renderUsercard();
    }
  }

  function renderActivityCard() {
    if (!activityCard || !activityWrap || !activityCardSlot) return;
    const isChatTab = state.tab === 'main' || state.tab === 'costream';
    activityWrap.hidden = !isChatTab;
    if (statusbar) statusbar.hidden = !isChatTab;
    if (pinOverlay) pinOverlay.hidden = !isChatTab || state.pinRemoved;
    if (pinBanner) pinBanner.hidden = state.pinCollapsed;
    if (pinRestoreChip) pinRestoreChip.hidden = !state.pinCollapsed;
    if (pinUnpinBtn) pinUnpinBtn.hidden = !state.mod;

    document.querySelectorAll('.activity-pill').forEach((pill) => {
      const match = pill.dataset.activity === state.activeActivity;
      pill.classList.toggle('active', match);
      pill.setAttribute('aria-expanded', String(match));
      const caret = pill.querySelector('.act-caret');
      if (caret) caret.textContent = match ? '▾' : '▸';
    });

    if (!state.activeActivity) {
      activityCardSlot.hidden = true;
      return;
    }

    activityCardSlot.hidden = false;
    if (state.activeActivity === 'poll') {
      const options = ['Ascent', 'Bind', 'Lotus'];
      const total = state.pollVotes.reduce((a, b) => a + b, 0);
      activityCard.innerHTML = `
        <div class="act-card-head">
          <div class="act-card-left">
            <span class="act-tag">POLL</span>
            <strong class="act-headline">Next map for game 3?</strong>
          </div>
          <div class="act-card-right">
            <span class="act-card-meta">${total} votes · 0:42</span>
            <button type="button" class="act-dismiss" data-act-dismiss="true" aria-label="Dismiss">✕</button>
          </div>
        </div>
        <div class="poll-options">
          ${options
            .map((opt, idx) => {
              const pct = Math.round((state.pollVotes[idx] / total) * 100);
              const voted = state.pollVoted === idx ? ' voted' : '';
              return `
                <button type="button" class="poll-opt${voted}" data-poll-ix="${idx}">
                  <span class="poll-bar" style="width:${pct}%"></span>
                  <span class="poll-label">${opt}</span>
                  <span class="poll-pct">${pct}% · ${state.pollVotes[idx]}</span>
                </button>
              `;
            })
            .join('')}
        </div>
      `;
    } else if (state.activeActivity === 'hypetrain') {
      activityCard.innerHTML = `
        <div class="act-card-head">
          <div class="act-card-left">
            <span class="act-tag">HYPE TRAIN</span>
            <strong class="act-headline">Level 3</strong>
          </div>
          <div class="act-card-right">
            <span class="act-card-meta">2:14 left</span>
            <button type="button" class="act-dismiss" data-act-dismiss="true" aria-label="Dismiss">✕</button>
          </div>
        </div>
        <div class="ht-meta">
          <strong>Total 3,420 pts</strong>
          <span>1,480 / 2,000 (74%)</span>
        </div>
        <div class="ht-track"><div class="ht-fill" style="width: 74%"></div></div>
        <div class="ht-contribs">
          <span class="ht-chip">kaizen_gg: 10 subs</span>
          <span class="ht-chip">mira_k: 500 bits</span>
        </div>
      `;
    } else if (state.activeActivity === 'shared') {
      activityCard.innerHTML = `
        <div class="act-card-head">
          <div class="act-card-left">
            <span class="act-tag">SHARED CHAT</span>
            <strong class="act-headline">2 participating channels</strong>
          </div>
          <div class="act-card-right">
            <button type="button" class="act-dismiss" data-act-dismiss="true" aria-label="Dismiss">✕</button>
          </div>
        </div>
        <div class="sc-chips">
          <span class="sc-chip"><span class="sc-av">T</span><strong>trausi</strong><span class="sc-host">Host</span></span>
          <span class="sc-chip"><span class="sc-av">V</span><span>vex_live</span></span>
        </div>
      `;
    }
  }

  // Native Backseater Usercard renderer (matches chatview/card.rs + usercard.rs)
  function renderUsercard() {
    if (!usercard || !ucBody || !state.currentCardUser) return;
    const { user, platform, color } = state.currentCardUser;
    const plat = PLATFORMS[platform] || PLATFORMS.twitch;
    const prof = USER_PROFILES[user] || {
      id: '39182746',
      created: platform === 'twitch' ? '2022-03-14' : undefined,
      followingSince: '2024-05-11',
      subLine: platform === 'twitch' ? '★ Tier 1 - Subscribed for 6 months' : '★ Subscribed for 5 months',
      avatarGrad: `linear-gradient(135deg, ${color}, #2a2a38)`,
    };

    if (ucWinTitle) ucWinTitle.textContent = `${user}'s Usercard`;

    // 64x64 rounded-md avatar (exact Streamer Mode hidden slot)
    const avatarHtml =
      state.streamer && !state.avatarRevealed
        ? `<button type="button" class="uc-avatar-box hidden-av" data-uc-reveal="true" title="Click to reveal avatar">
            <span class="uc-av-icon">🕶</span>
            <span class="uc-av-sub">hidden</span>
            <span class="uc-av-sub">click to show</span>
          </button>`
        : `<div class="uc-avatar-box" style="background:${prof.avatarGrad}">
            <span class="uc-av-initials">${escapeHtml(user.replace(/^@/, '').slice(0, 2).toUpperCase())}</span>
          </div>`;

    const isTwitch = platform === 'twitch';
    const isKick = platform === 'kick';
    const isYoutube = platform === 'youtube';
    const modCardBtn =
      isTwitch && state.mod ? '<span class="uc-ghost-btn">Mod card ↗</span>' : '';

    const statLines = [];
    if (prof.id) {
      statLines.push(
        `<div class="uc-stat-line">ID: ${escapeHtml(prof.id)} <span class="uc-copy-id" title="Copy ID">⧉</span></div>`
      );
    }
    if (prof.unavailable) {
      statLines.push(`<div class="uc-stat-line">${escapeHtml(prof.unavailable)}</div>`);
    } else {
      if (isTwitch && prof.created) {
        statLines.push(`<div class="uc-stat-line">Created: ${escapeHtml(prof.created)}</div>`);
      }
      if (prof.followingSince) {
        statLines.push(`<div class="uc-stat-line">❤ Following since ${escapeHtml(prof.followingSince)}</div>`);
      } else if (!prof.isBroadcaster) {
        statLines.push('<div class="uc-stat-line">Not following this channel</div>');
      }
      if (prof.subLine) {
        statLines.push(`<div class="uc-stat-line">${escapeHtml(prof.subLine)}</div>`);
      }
      if (isKick && prof.isMod) {
        statLines.push('<div class="uc-stat-line">★ Moderator</div>');
      }
    }

    // Account action (Block / Unblock on Twitch)
    const isBlocked = state.blockedUsers.has(user);
    const blockBtnHtml =
      isTwitch && !prof.isBroadcaster
        ? `<div class="uc-acct-row">
            <button type="button" class="uc-btn ${isBlocked ? 'outline' : 'danger'}" data-uc-block="${escapeHtml(user)}">
              ${isBlocked ? 'Unblock on Twitch' : 'Block on Twitch'}
            </button>
          </div>`
        : '';

    // Moderation card (matches card.rs::usercard_actions)
    let modCardHtml = '';
    const canModeratePlatform = isTwitch || isKick || isYoutube;
    if (state.mod && canModeratePlatform && !prof.isBroadcaster) {
      const presets = isKick
        ? ['1s', '1m', '10m', '30m', '1h', '4h', '1d', '3d', '1w']
        : ['1s', '1m', '10m', '30m', '1h', '4h', '1d', '3d', '1w', '2w'];
      const showBanTimeout = !prof.isMod;
      const timeoutSection = showBanTimeout
        ? `
          <div class="uc-mod-sec">
            <div class="uc-sec-lbl">Timeout</div>
            <div class="uc-chip-row">
              ${presets.map((p) => `<button type="button" class="uc-btn" data-uc-timeout="${p}">${p}</button>`).join('')}
            </div>
            <form class="uc-input-row" data-uc-custom-to="true">
              <input type="text" class="uc-input" placeholder="90s, 10m, 1h30m…" aria-label="Custom timeout duration" />
              <button type="submit" class="uc-btn">Timeout</button>
            </form>
          </div>
          <div class="uc-chip-row">
            <button type="button" class="uc-btn danger" data-uc-action="ban">${isYoutube ? 'Hide user' : 'Ban'}</button>
            <button type="button" class="uc-btn" data-uc-action="unban">${isYoutube ? 'Unhide' : 'Unban'}</button>
          </div>
          ${
            isTwitch
              ? `<div class="uc-mod-sec">
                  <div class="uc-sec-lbl">Warn</div>
                  <form class="uc-input-row" data-uc-warn="true">
                    <input type="text" class="uc-input" placeholder="Warning reason…" aria-label="Warning reason" />
                    <button type="submit" class="uc-btn">Warn</button>
                  </form>
                </div>`
              : ''
          }
        `
        : '';

      const roleSection = isTwitch
        ? `<div class="uc-mod-sec">
            <div class="uc-sec-lbl">Role</div>
            <div class="uc-chip-row">
              <button type="button" class="uc-btn" data-uc-role="Mod">Mod</button>
              <button type="button" class="uc-btn" data-uc-role="Unmod">Unmod</button>
              <button type="button" class="uc-btn" data-uc-role="VIP">VIP</button>
              <button type="button" class="uc-btn" data-uc-role="Unvip">Unvip</button>
            </div>
          </div>`
        : '';

      if (timeoutSection || roleSection) {
        modCardHtml = `<div class="uc-mod-card">${timeoutSection}${roleSection}</div>`;
      }
    }

    // Recent messages rendered like real chat lines
    const recent = (TAB_MESSAGES[state.tab] || []).filter(
      (m) => !m.type && m.user === user && m.platform === platform
    );
    const msgsHtml = recent.length
      ? recent.map((m) => renderMessageRow(m, { plain: true })).join('')
      : '<div class="uc-empty">No recent messages in this channel.</div>';

    ucBody.innerHTML = `
      <div class="uc-hdr">
        ${avatarHtml}
        <div class="uc-hdr-lines">
          <div class="uc-name-line">
            <strong class="uc-display-name" style="color:${color}">${escapeHtml(user)}</strong>
            <img src="${plat.icon}" alt="${plat.label}" width="14" height="14" />
            <span class="uc-ghost-btn">Channel ↗</span>
            ${modCardBtn}
          </div>
          ${statLines.join('')}
        </div>
      </div>
      ${blockBtnHtml}
      ${modCardHtml}
      <div class="uc-messages-sec">
        <div class="uc-sec-lbl">Recent messages (${recent.length})</div>
        <div class="uc-messages-list">${msgsHtml}</div>
      </div>
    `;
  }

  // Activity pill click, poll voting, dismiss
  activityWrap?.addEventListener('click', (e) => {
    if (e.target.closest('[data-act-dismiss]')) {
      state.activeActivity = null;
      renderActivityCard();
      return;
    }
    const pill = e.target.closest('.activity-pill');
    if (pill) {
      const key = pill.dataset.activity;
      state.activeActivity = state.activeActivity === key ? null : key;
      renderActivityCard();
      return;
    }
    const opt = e.target.closest('.poll-opt');
    if (opt) {
      const ix = Number(opt.dataset.pollIx);
      if (state.pollVoted !== ix) {
        if (state.pollVoted !== null) state.pollVotes[state.pollVoted]--;
        state.pollVoted = ix;
        state.pollVotes[ix]++;
        renderActivityCard();
      }
    }
  });

  // Pin collapse / restore / unpin
  pinClose?.addEventListener('click', () => {
    state.pinCollapsed = true;
    renderActivityCard();
  });
  pinRestoreChip?.addEventListener('click', () => {
    state.pinCollapsed = false;
    renderActivityCard();
  });
  pinUnpinBtn?.addEventListener('click', () => {
    state.pinRemoved = true;
    renderActivityCard();
  });

  // Expandable gift recipients in Events panel
  giftExpandBtn?.addEventListener('click', () => {
    if (!giftRecipients) return;
    const expanded = giftRecipients.hidden;
    giftRecipients.hidden = !expanded;
    giftExpandBtn.textContent = expanded ? '▾ hide' : '▸ show';
  });

  // Tab switching
  document.querySelectorAll('.app-tab').forEach((tabBtn) => {
    tabBtn.addEventListener('click', () => {
      state.tab = tabBtn.dataset.tab;
      document.querySelectorAll('.app-tab').forEach((b) => {
        const active = b.dataset.tab === state.tab;
        b.classList.toggle('active', active);
        b.setAttribute('aria-selected', String(active));
      });
      if (state.tab === 'mentions' && tabMentions) {
        tabMentions.classList.remove('unread');
      }
      if (usercard) usercard.hidden = true;
      state.replyingTo = null;
      syncReplyBar();
      syncLayout();
      renderActivityCard();
      renderChatLog();
    });
  });

  // Preview theme buttons
  document.querySelectorAll('.pill-toggle[data-app-theme]').forEach((btn) => {
    btn.addEventListener('click', () => {
      state.appTheme = btn.dataset.appTheme;
      appWin.setAttribute('data-app-theme', state.appTheme);
      document.querySelectorAll('.pill-toggle[data-app-theme]').forEach((b) => {
        b.classList.toggle('active', b === btn);
      });
    });
  });

  function syncLayout() {
    if (!appGrid || !panelPool) return;
    const isChatTab = state.tab === 'main' || state.tab === 'costream';
    const hasSplit = isChatTab && layoutContains('split');
    const hasEvents = isChatTab && layoutContains('events');
    const singlePanel =
      !isChatTab || (state.layout.length === 1 && state.layout[0].panels.length === 1);

    // Park all panel cells back into pool before rebuilding columns/rows
    Object.values(panelCells).forEach((cell) => {
      if (cell) panelPool.appendChild(cell);
    });
    appGrid.innerHTML = '';

    const activeCols = isChatTab
      ? state.layout
      : [{ share: 1, panels: [{ kind: 'chat', share: 1 }] }];

    activeCols.forEach((col, ci) => {
      if (ci > 0) {
        const div = document.createElement('div');
        div.className = 'col-divider';
        appGrid.appendChild(div);
      }
      const colEl = document.createElement('div');
      colEl.className = 'app-col';
      colEl.style.flex = `${col.share} 1 0`;

      col.panels.forEach((panel, ri) => {
        if (ri > 0) {
          const rdiv = document.createElement('div');
          rdiv.className = 'row-divider';
          colEl.appendChild(rdiv);
        }
        const cell = panelCells[panel.kind];
        if (cell) {
          cell.style.flex = `${panel.share} 1 0`;
          colEl.appendChild(cell);
        }
      });
      appGrid.appendChild(colEl);
    });

    if (chatPanelHdr) chatPanelHdr.hidden = singlePanel;
    if (composerFilterBtn) composerFilterBtn.hidden = !(isChatTab && singlePanel);
    if (!hasSplit && state.openFilterPane === 'split') {
      state.openFilterPane = null;
      renderFilterPopup();
    }
    composerSplitBtn?.classList.toggle('active', hasSplit);
    appWin.setAttribute('data-events', String(hasEvents));
    appWin.setAttribute('data-split', String(hasSplit));
  }

  function syncToggles() {
    const hasEvents = layoutContains('events');
    const hasSplit = layoutContains('split');
    appWin.setAttribute('data-mod', String(state.mod));
    appWin.setAttribute('data-streamer', String(state.streamer));
    if (streamerBanner) {
      streamerBanner.hidden = !state.streamer || state.streamerBannerDismissed;
    }
    toggleEvents?.classList.toggle('active', hasEvents);
    toggleEvents?.setAttribute('aria-pressed', String(hasEvents));
    toggleSplit?.classList.toggle('active', hasSplit);
    toggleSplit?.setAttribute('aria-pressed', String(hasSplit));
    toggleMod?.classList.toggle('active', state.mod);
    toggleMod?.setAttribute('aria-pressed', String(state.mod));
    toggleStreamer?.classList.toggle('active', state.streamer);
    toggleStreamer?.setAttribute('aria-pressed', String(state.streamer));
    toggleLive?.classList.toggle('active', state.live);
    toggleLive?.setAttribute('aria-pressed', String(state.live));
    syncLayout();
    renderActivityCard();
    renderChatLog();
    renderFilterPopup();
  }

  toggleEvents?.addEventListener('click', () => {
    setPanelEnabled('events', !layoutContains('events'));
    syncToggles();
  });
  toggleSplit?.addEventListener('click', () => {
    setPanelEnabled('split', !layoutContains('split'));
    syncToggles();
  });
  composerSplitBtn?.addEventListener('click', () => {
    setPanelEnabled('split', !layoutContains('split'));
    syncToggles();
  });

  // Panel move arrows (◀ ▲ ▼ ▶), remove (✕), and Chat Filters trigger
  appWin.addEventListener('click', (e) => {
    const moveBtn = e.target.closest('[data-move-panel]');
    if (moveBtn) {
      movePanel(moveBtn.dataset.movePanel, moveBtn.dataset.moveDir);
      return;
    }

    const removeBtn = e.target.closest('[data-remove-panel]');
    if (removeBtn) {
      setPanelEnabled(removeBtn.dataset.removePanel, false);
      syncToggles();
      return;
    }

    const filterBtn = e.target.closest('[data-open-filter]');
    if (filterBtn && filterPopup) {
      const pane = filterBtn.dataset.openFilter;
      if (state.openFilterPane === pane) {
        state.openFilterPane = null;
        renderFilterPopup();
        return;
      }
      state.openFilterPane = pane;
      renderFilterPopup();
      // Position popover neatly near the clicked button inside #app-window
      const winRect = appWin.getBoundingClientRect();
      const btnRect = filterBtn.getBoundingClientRect();
      const popW = 236;
      const popH = filterPopup.offsetHeight || 295;
      let left = btnRect.right - winRect.left - popW;
      left = Math.max(8, Math.min(left, winRect.width - popW - 8));
      let top = btnRect.bottom - winRect.top + 6;
      if (top + popH > winRect.height - 8) {
        top = Math.max(8, btnRect.top - winRect.top - popH - 6);
      }
      filterPopup.style.left = `${left}px`;
      filterPopup.style.top = `${top}px`;
      return;
    }

    // Dismiss filter popup when clicking outside it
    if (state.openFilterPane && filterPopup && !filterPopup.contains(e.target)) {
      state.openFilterPane = null;
      renderFilterPopup();
    }
  });

  filterPopup?.addEventListener('change', (e) => {
    const input = e.target.closest('[data-fp-key]');
    if (!input || !state.openFilterPane) return;
    state.filters[state.openFilterPane][input.dataset.fpKey] = input.checked;
    renderChatLog();
    renderFilterPopup();
  });

  filterPopup?.addEventListener('click', (e) => {
    if (e.target.closest('[data-fp-reset]') && state.openFilterPane) {
      state.filters[state.openFilterPane] = defaultFilter();
      renderChatLog();
      renderFilterPopup();
    }
  });

  activeFilterClear?.addEventListener('click', () => {
    state.filters.primary = defaultFilter();
    renderChatLog();
    renderFilterPopup();
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      if (state.openFilterPane) {
        state.openFilterPane = null;
        renderFilterPopup();
      } else if (usercard && !usercard.hidden) {
        usercard.hidden = true;
      }
    }
  });
  toggleMod?.addEventListener('click', () => {
    state.mod = !state.mod;
    syncToggles();
  });
  toggleStreamer?.addEventListener('click', () => {
    state.streamer = !state.streamer;
    state.streamerBannerDismissed = false;
    state.avatarRevealed = false;
    syncToggles();
  });
  streamerOff?.addEventListener('click', () => {
    state.streamer = false;
    syncToggles();
  });
  streamerDismiss?.addEventListener('click', () => {
    state.streamerBannerDismissed = true;
    syncToggles();
  });
  toggleLive?.addEventListener('click', () => {
    state.live = !state.live;
    syncToggles();
  });

  // Hover pause on chat log
  logPane?.addEventListener('mouseenter', () => {
    if (!state.live || state.tab !== 'main') return;
    state.paused = true;
    if (pausePill) pausePill.hidden = false;
  });
  logPane?.addEventListener('mouseleave', () => {
    state.paused = false;
    if (pausePill) pausePill.hidden = true;
    chatLog.scrollTop = chatLog.scrollHeight;
  });

  // Reply bar
  function syncReplyBar() {
    if (!replyBarWrap) return;
    if (!state.replyingTo) {
      replyBarWrap.hidden = true;
      return;
    }
    if (replyBarUser) replyBarUser.textContent = state.replyingTo.user;
    if (replyBarText) replyBarText.textContent = stripTags(state.replyingTo.text);
    replyBarWrap.hidden = false;
  }

  replyBarClose?.addEventListener('click', () => {
    state.replyingTo = null;
    syncReplyBar();
  });

  // Usercard interactions
  ucClose?.addEventListener('click', () => {
    if (usercard) usercard.hidden = true;
  });

  ucBody?.addEventListener('click', (e) => {
    if (!state.currentCardUser) return;
    const target = state.currentCardUser.user;
    const list = TAB_MESSAGES[state.tab];

    if (e.target.closest('[data-uc-reveal]')) {
      state.avatarRevealed = true;
      renderUsercard();
      return;
    }

    const blockBtn = e.target.closest('[data-uc-block]');
    if (blockBtn) {
      if (state.blockedUsers.has(target)) {
        state.blockedUsers.delete(target);
      } else {
        state.blockedUsers.add(target);
      }
      renderUsercard();
      return;
    }

    const toBtn = e.target.closest('[data-uc-timeout]');
    if (toBtn) {
      const dur = toBtn.dataset.ucTimeout;
      list.forEach((m) => { if (m.user === target) m.struck = true; });
      list.push({
        id: `n-${Date.now()}`,
        type: 'notice',
        text: `<strong>you</strong> timed out <strong>${escapeHtml(target)}</strong> for ${escapeHtml(dur)}`,
      });
      renderChatLog();
      return;
    }

    const actBtn = e.target.closest('[data-uc-action]');
    if (actBtn) {
      const act = actBtn.dataset.ucAction;
      if (act === 'ban') {
        list.forEach((m) => { if (m.user === target) m.struck = true; });
        list.push({ id: `n-${Date.now()}`, type: 'notice', text: `<strong>you</strong> banned <strong>${escapeHtml(target)}</strong>` });
      } else if (act === 'unban') {
        list.push({ id: `n-${Date.now()}`, type: 'notice', text: `<strong>you</strong> unbanned <strong>${escapeHtml(target)}</strong>` });
      }
      renderChatLog();
      return;
    }

    const roleBtn = e.target.closest('[data-uc-role]');
    if (roleBtn) {
      const role = roleBtn.dataset.ucRole;
      list.push({
        id: `n-${Date.now()}`,
        type: 'notice',
        text: `Ran <code>/${role.toLowerCase()} ${escapeHtml(target)}</code>`,
      });
      renderChatLog();
    }
  });

  ucBody?.addEventListener('submit', (e) => {
    e.preventDefault();
    if (!state.currentCardUser) return;
    const target = state.currentCardUser.user;
    const list = TAB_MESSAGES[state.tab];
    const input = e.target.querySelector('input');
    const val = input?.value.trim();
    if (!val) return;
    input.value = '';
    if (e.target.matches('[data-uc-custom-to]')) {
      list.forEach((m) => { if (m.user === target) m.struck = true; });
      list.push({
        id: `n-${Date.now()}`,
        type: 'notice',
        text: `<strong>you</strong> timed out <strong>${escapeHtml(target)}</strong> for ${escapeHtml(val)}`,
      });
    } else if (e.target.matches('[data-uc-warn]')) {
      list.push({
        id: `n-${Date.now()}`,
        type: 'notice',
        text: `<strong>you</strong> warned <strong>${escapeHtml(target)}</strong>: ${escapeHtml(val)}`,
      });
    }
    renderChatLog();
  });

  chatLog.addEventListener('click', (e) => {
    const amBtn = e.target.closest('[data-am]');
    if (amBtn) {
      state.automodState = amBtn.dataset.am === 'allow' ? 'allowed' : 'denied';
      renderChatLog();
      return;
    }

    const hoverReply = e.target.closest('[data-hover-reply]');
    if (hoverReply) {
      const msg = (TAB_MESSAGES[state.tab] || []).find((m) => m.id === hoverReply.dataset.hoverReply);
      if (msg) {
        state.replyingTo = msg;
        syncReplyBar();
        composerInput?.focus();
      }
      return;
    }

    const hoverPin = e.target.closest('[data-hover-pin]');
    if (hoverPin) {
      const msg = (TAB_MESSAGES[state.tab] || []).find((m) => m.id === hoverPin.dataset.hoverPin);
      if (msg && pinBanner) {
        state.pinRemoved = false;
        state.pinCollapsed = false;
        const pinLine = pinBanner.querySelector('.pin-msg-line');
        if (pinLine) {
          const badgesHtml = (msg.badges || []).map((b) => renderBadge(msg.platform, b)).join('');
          pinLine.innerHTML = `
            <img src="${(PLATFORMS[msg.platform] || PLATFORMS.twitch).icon}" alt="" width="14" height="14" class="plat-icon" />
            <span class="c-time">${msg.time}</span>
            ${badgesHtml}
            <span class="pin-author" style="color:${msg.color}">${escapeHtml(msg.user)}:</span>
            <span>${msg.text}</span>
          `;
        }
        renderActivityCard();
      }
      return;
    }

    const modBtn = e.target.closest('.mod-btn');
    if (modBtn) {
      const id = modBtn.dataset.id;
      const action = modBtn.dataset.mod;
      const list = TAB_MESSAGES[state.tab];
      const msg = list.find((m) => m.id === id);
      if (msg) {
        if (action === 'delete') {
          msg.struck = true;
          list.push({ id: `n-${Date.now()}`, type: 'notice', text: `Deleted message from <strong>${escapeHtml(msg.user)}</strong>` });
        } else if (action === 'timeout') {
          list.forEach((m) => { if (m.user === msg.user) m.struck = true; });
          list.push({ id: `n-${Date.now()}`, type: 'notice', text: `<strong>you</strong> timed out <strong>${escapeHtml(msg.user)}</strong> for 10m` });
        } else if (action === 'ban') {
          list.forEach((m) => { if (m.user === msg.user) m.struck = true; });
          list.push({ id: `n-${Date.now()}`, type: 'notice', text: `<strong>you</strong> banned <strong>${escapeHtml(msg.user)}</strong>` });
        }
        renderChatLog();
      }
      return;
    }

    const userBtn = e.target.closest('.c-user');
    if (userBtn && usercard) {
      state.avatarRevealed = false;
      state.currentCardUser = {
        user: userBtn.dataset.user,
        platform: userBtn.dataset.platform,
        color: userBtn.dataset.color,
      };
      renderUsercard();
      usercard.hidden = false;
    }
  });

  // Send target switcher (icon-only prefix pill inside input, matches composer.rs)
  const TARGET_CYCLE = ['twitch', 'kick', 'youtube', 'both'];
  sendTargetBtn?.addEventListener('click', () => {
    const ix = (TARGET_CYCLE.indexOf(state.sendTarget) + 1) % TARGET_CYCLE.length;
    state.sendTarget = TARGET_CYCLE[ix];
    sendTargetBtn.dataset.target = state.sendTarget;
    if (state.sendTarget === 'both') {
      if (sendTargetIcon) sendTargetIcon.src = PLATFORMS.twitch.icon;
      if (sendTargetIcon2) sendTargetIcon2.hidden = false;
      sendTargetBtn.title = 'Sending to Twitch + Kick (click to switch)';
      if (composerInput) composerInput.placeholder = 'Send a message to Twitch + Kick';
    } else {
      const p = PLATFORMS[state.sendTarget];
      if (sendTargetIcon) sendTargetIcon.src = p.icon;
      if (sendTargetIcon2) sendTargetIcon2.hidden = true;
      sendTargetBtn.title = `Sending to ${p.label} (click to switch)`;
      if (composerInput) composerInput.placeholder = `Send a message to ${p.label}`;
    }
  });

  composer?.addEventListener('submit', (e) => {
    e.preventDefault();
    const raw = composerInput?.value.trim();
    if (!raw) return;
    composerInput.value = '';

    if (state.tab === 'whispers') {
      TAB_MESSAGES.whispers.push({
        id: `w-${Date.now()}`,
        type: 'whisper',
        time: nextDemoHHMM(),
        from: 'you',
        to: 'vex_live',
        color: '#57d98a',
        text: raw,
      });
      renderChatLog();
      return;
    }

    const list = TAB_MESSAGES[state.tab] || TAB_MESSAGES.main;
    if (raw.startsWith('/announce ')) {
      list.push({
        id: `ev-${Date.now()}`,
        type: 'event',
        kind: 'announce',
        platform: 'twitch',
        time: nextDemoHHMM(),
        header: '📢 Announcement',
        submsg: { platform: 'twitch', time: nextDemoHHMM(), user: 'trausi', color: '#a06bff', text: raw.slice(10) },
      });
    } else if (raw.startsWith('/')) {
      list.push({
        id: `cmd-${Date.now()}`,
        type: 'notice',
        text: `Ran command <code>${escapeHtml(raw)}</code>`,
      });
    } else {
      const targets = state.sendTarget === 'both' ? ['twitch', 'kick'] : [state.sendTarget];
      const replyRef = state.replyingTo
        ? { to: state.replyingTo.user, text: stripTags(state.replyingTo.text) }
        : undefined;
      state.replyingTo = null;
      syncReplyBar();
      targets.forEach((plat) => {
        list.push({
          id: `u-${Date.now()}-${plat}`,
          platform: plat,
          time: nextDemoHHMM(),
          badges: ['broadcaster'],
          user: 'trausi',
          color: '#a06bff',
          reply: replyRef,
          text: escapeHtml(raw),
        });
      });
    }
    renderChatLog();
  });

  // Gentle live demo feed + subtle viewer count updates
  const prefersReducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  if (!prefersReducedMotion) {
    setInterval(() => {
      if (!state.live || state.paused || state.tab !== 'main') return;
      const sample = LIVE_POOL[liveIdx % LIVE_POOL.length];
      liveIdx++;
      TAB_MESSAGES.main.push({
        id: `live-${Date.now()}`,
        platform: sample.platform,
        time: nextDemoHHMM(),
        badges: sample.badges,
        user: sample.user,
        color: sample.color,
        paint: sample.paint,
        text: sample.text,
      });
      if (TAB_MESSAGES.main.length > 22) {
        TAB_MESSAGES.main.shift();
      }
      renderChatLog();
    }, 3800);

    setInterval(() => {
      if (!state.live) return;
      const jitter = (n, span) => Math.max(10, n + Math.floor(Math.random() * (span * 2 + 1)) - span);
      state.viewerCounts.twitch = jitter(state.viewerCounts.twitch, 14);
      state.viewerCounts.kick = jitter(state.viewerCounts.kick, 8);
      state.viewerCounts.youtube = jitter(state.viewerCounts.youtube, 5);
      state.viewerCounts.tiktok = jitter(state.viewerCounts.tiktok, 4);
      const total =
        state.viewerCounts.twitch +
        state.viewerCounts.kick +
        state.viewerCounts.youtube +
        state.viewerCounts.tiktok;
      const setTxt = (id, val) => {
        const el = document.getElementById(id);
        if (el) el.textContent = val.toLocaleString();
      };
      setTxt('count-twitch', state.viewerCounts.twitch);
      setTxt('count-kick', state.viewerCounts.kick);
      setTxt('count-yt', state.viewerCounts.youtube);
      setTxt('count-tt', state.viewerCounts.tiktok);
      setTxt('count-total', total);
    }, 4500);
  }

  // Initial render
  syncToggles();

  // ── Latest Stable Release lookup (GitHub Releases API) ────────────────────
  // GitHub's `/releases/latest` automatically returns the newest non-prerelease
  // (stable) release. Fallback links/version in HTML remain valid if offline.
  const versionEls = document.querySelectorAll('[data-release-version]');
  if (versionEls.length > 0) {
    fetch('https://api.github.com/repos/Lonanche/backseater/releases/latest', {
      headers: { Accept: 'application/vnd.github+json' },
    })
      .then((res) => (res.ok ? res.json() : null))
      .then((rel) => {
        if (!rel || !rel.tag_name) return;
        versionEls.forEach((el) => {
          el.textContent = rel.tag_name;
        });
        if (rel.html_url) {
          document.querySelectorAll('[data-release-link]').forEach((a) => {
            a.href = rel.html_url;
          });
        }
        const assets = Array.isArray(rel.assets) ? rel.assets : [];
        const setup = assets.find((a) => /setup\.exe$/i.test(a.name));
        const portable = assets.find((a) => /portable\.zip$/i.test(a.name));
        if (setup?.browser_download_url) {
          document.querySelectorAll('[data-download-setup]').forEach((a) => {
            a.href = setup.browser_download_url;
          });
        }
        if (portable?.browser_download_url) {
          document.querySelectorAll('[data-download-portable]').forEach((a) => {
            a.href = portable.browser_download_url;
          });
        }
      })
      .catch(() => {});
  }

  // ── Interactive OBS Browser Source Preview ────────────────────────────────
  const obsChat = document.getElementById('obs-chat');
  const obsHideBots = document.getElementById('obs-hide-bots');
  const obsHideCmds = document.getElementById('obs-hide-cmds');
  const obsShowEvents = document.getElementById('obs-show-events');
  const obsOutline = document.getElementById('obs-outline');
  const obsTopDown = document.getElementById('obs-top-down');

  function syncObsPreview() {
    if (!obsChat) return;
    obsChat.querySelectorAll('.obs-is-bot').forEach((el) => {
      el.hidden = Boolean(obsHideBots?.checked);
    });
    obsChat.querySelectorAll('.obs-is-cmd').forEach((el) => {
      el.hidden = Boolean(obsHideCmds?.checked);
    });
    obsChat.querySelectorAll('.obs-is-event').forEach((el) => {
      el.hidden = !obsShowEvents?.checked;
    });
    obsChat.classList.toggle('outline', Boolean(obsOutline?.checked));
    obsChat.classList.toggle('top-down', Boolean(obsTopDown?.checked));
  }

  [obsHideBots, obsHideCmds, obsShowEvents, obsOutline, obsTopDown].forEach((input) => {
    input?.addEventListener('change', syncObsPreview);
  });
  syncObsPreview();
})();
