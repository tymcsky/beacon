// A stand-in for Tauri's API, so the UI can be opened in a plain browser and
// photographed (see shoot.js). Every command answers from the sample data
// below; commands that change something answer with nothing. Not loaded by
// the app.

(() => {
  const now = Date.now();
  const min = 60_000;
  const hex = (seed, len) => {
    let h = 2166136261;
    let out = "";
    while (out.length < len) {
      for (const c of seed + out.length) h = Math.imul(h ^ c.charCodeAt(0), 16777619) >>> 0;
      out += h.toString(16).padStart(8, "0");
    }
    return out.slice(0, len);
  };
  const person = (name, photo) => ({ id: hex(name, 64), name, photo: photo ? hex(`photo-${name}`, 64) : null });

  const me = person("Tyler", true);
  const maya = person("Maya", true);
  const jonah = person("Jonah", false);
  const priya = person("Priya", true);
  const deshawn = person("Deshawn", false);
  const kat = person("Kat", true);
  const people = [me, maya, jonah, priya, deshawn, kat];

  const server = (name, online, members, photo) => ({
    id: hex(`server-${name}`, 32),
    name,
    online,
    owned: name !== "Minecraft SMP",
    members,
    photo: photo ? hex(`server-photo-${name}`, 64) : null,
  });
  const squad = server("Friday Night Squad", 4, [me, maya, jonah, priya, deshawn, kat], true);
  const valorant = server("Valorant 5-stack", 2, [me, maya, jonah, priya, deshawn], false);
  const smp = server("Minecraft SMP", 0, [me, kat, deshawn], true);
  const servers = [squad, valorant, smp];

  const dm = { id: hex("dm-maya", 32), peer_id: maya.id, name: maya.name, delivered_ms: now - 2 * min, last_ms: now - 2 * min, request: false };
  const dmRequest = { id: hex("dm-kat", 32), peer_id: kat.id, name: kat.name, delivered_ms: 0, last_ms: now - 50 * min, request: true };

  const statuses = {
    [maya.id]: { availability: "online", game: "Valorant", game_since_ms: now - 42 * min },
    [jonah.id]: { availability: "online", game: null, game_since_ms: 0 },
    [priya.id]: { availability: "idle", game: null, game_since_ms: 0 },
    [deshawn.id]: { availability: "dnd", game: "Elden Ring", game_since_ms: now - 95 * min },
  };

  const image = (seed, width, height, name = "screenshot.png") => ({
    hash: hex(`img-${seed}`, 64),
    size: 1_400_000,
    name,
    mime: "image/png",
    width,
    height,
    duration_ms: 0,
    thumbnail: null,
  });

  let seq = 0;
  const msg = (srv, author, body, agoMin, extra = {}) => ({
    id: hex(`msg-${seq++}`, 32),
    server_id: srv.id,
    author_id: author.id,
    author_name: author.name,
    body,
    sent_at_ms: now - agoMin * min,
    mine: author === me,
    attachments: [],
    previews: [],
    edited_at_ms: null,
    reply_to: null,
    mentions: [],
    mentions_me: false,
    reactions: [],
    pinned: null,
    ...extra,
  });

  const first = msg(squad, jonah, "anyone up for ranked tonight? I'm free after 8", 180);
  const feeds = {
    [squad.id]: [
      first,
      msg(squad, maya, "yes!! finally", 178, { reactions: [{ emoji: "🔥", by: [jonah.id, priya.id], mine: false }] }),
      msg(squad, priya, "I'm in but I might be 15 min late, dinner", 175),
      msg(squad, deshawn, "check out this clutch from last night", 120, { attachments: [image("clutch", 1920, 1080, "clutch.png")] }),
      msg(squad, me, "that's actually insane 😂", 118, {
        reply_to: { id: hex("msg-3", 32), found: true, author_id: deshawn.id, author_name: deshawn.name, quote: "check out this clutch from last night", media: true },
        reactions: [
          { emoji: "😂", by: [me.id, maya.id, deshawn.id], mine: true },
          { emoji: "👍", by: [jonah.id], mine: false },
        ],
      }),
      msg(squad, kat, "patch notes for tonight's update look wild", 60, {
        previews: [
          {
            url: "https://example.com/patch-notes",
            site_name: "Example News",
            title: "Patch 9.04: agent changes, new map rotation and ranked fixes",
            description: "Everything that changes in today's update, from agent balance to the ranked queue.",
            image: image("patch", 1200, 630, "patch.jpg"),
            direct: false,
            large_image: true,
          },
        ],
      }),
      msg(squad, maya, `@Tyler can you host the call tonight? your connection is the best`, 12, {
        mentions: [me.id],
        mentions_me: true,
        pinned: { by_id: jonah.id, at_ms: now - 10 * min },
      }),
      msg(squad, me, "yeah I'll start it at 8. bring snacks", 9, { edited_at_ms: now - 8 * min }),
      msg(squad, jonah, "lets gooo", 3),
    ],
    [valorant.id]: [msg(valorant, maya, "scrims moved to Sunday", 300)],
    [smp.id]: [],
    [dm.id]: [
      msg(dm, maya, "did you see the new trailer?", 30),
      msg(dm, me, "not yet, send it", 28),
      msg(dm, maya, "https://example.com/trailer", 2),
    ],
    [dmRequest.id]: [msg(dmRequest, kat, "hey! saw you in the SMP server, want to team up?", 50)],
  };
  for (const id of [dm.id, dmRequest.id]) for (const m of feeds[id]) m.server_id = id;

  const sounds = [
    { id: hex("snd-airhorn", 32), name: "airhorn", author_id: maya.id, duration_ms: 1800, can_remove: false },
    { id: hex("snd-bruh", 32), name: "bruh", author_id: me.id, duration_ms: 900, can_remove: true },
    { id: hex("snd-gg", 32), name: "gg ez", author_id: jonah.id, duration_ms: 1400, can_remove: false },
    { id: hex("snd-nice", 32), name: "nice", author_id: priya.id, duration_ms: 700, can_remove: false },
  ];

  const mediaState = (extra = {}) => ({ muted: false, deafened: false, camera: null, screen: null, ...extra });
  const callPeers = [
    { id: maya.id, name: maya.name, state: mediaState({ camera: { codec: "avc1.64002a", width: 1280, height: 720 } }), relayed: false },
    { id: jonah.id, name: jonah.name, state: mediaState({ muted: true }), relayed: false },
    { id: priya.id, name: priya.name, state: mediaState({ screen: { codec: "avc1.64002a", width: 1920, height: 1080 } }), relayed: true },
  ];
  const callInfo = (serverId) => ({
    server_id: serverId,
    state: mediaState(),
    peers: callPeers,
    input: "Microphone (Blue Yeti)",
    output: "Speakers (Realtek Audio)",
    audio_error: null,
  });

  // Which scene shoot.js asked for, e.g. { inCall: true }.
  const scene = window.__BEACON_SCENE__ ?? {};
  let current = scene.inCall ? callInfo(squad.id) : null;

  const findServer = (id) => servers.find((s) => s.id === id);
  const feedOf = (id) => feeds[id] ?? [];

  const commands = {
    app_version: () => "0.1.4",
    update_ready: () => (scene.update ? { version: "0.1.5", notes: "Faster screenshare and a new soundboard." } : null),
    check_for_update: () => null,
    whoami: () => ({ id: me.id, name: me.name, avatar: me.photo }),
    activity: () => ({
      prefs: { status: "online", share_game: true, notify_mentions: true, notify_messages: false, notify_calls: true, notify_dms: true, close_to_tray: true },
      unread: [
        { id: valorant.id, count: 3, mentions: 0 },
        { id: dm.id, count: 1, mentions: 0 },
      ],
      me: { mode: "online", shown: "online", game: "Valorant", game_since_ms: now - 20 * min, detected: "Valorant" },
    }),
    avatars: () => people.filter((p) => p.photo).map((p) => ({ id: p.id, hash: p.photo })),
    server_photos: () => servers.filter((s) => s.photo).map((s) => ({ id: s.id, hash: s.photo })),
    list_servers: () => (scene.empty ? [] : servers).map(({ id, name, online, owned }) => ({ id, name, online, owned })),
    list_dms: () => (scene.empty ? [] : [dm, dmRequest]),
    messages: ({ serverId }) => feedOf(serverId),
    statuses: ({ serverId }) => {
      const s = findServer(serverId);
      const ids = s ? s.members.map((m) => m.id) : [maya.id];
      return ids.filter((id) => statuses[id]).map((id) => ({ id, ...statuses[id] }));
    },
    server_info: ({ serverId }) => {
      const s = findServer(serverId) ?? squad;
      const members = s.members.map((m, i) => ({ id: m.id, name: m.name, joined: true, standing: "joined", at_ms: now - (30 - i) * 24 * 60 * min }));
      members.push({ id: hex("gone", 64), name: "Sam", joined: false, standing: "left", at_ms: now - 3 * 24 * 60 * min });
      return { id: s.id, name: s.name, creator_id: me.id, can_delete: s.owned, legacy: false, members };
    },
    can_delete_server: ({ serverId }) => findServer(serverId)?.owned ?? false,
    people: () =>
      people.filter((p) => p !== me).map((p) => ({
        id: p.id,
        name: p.name,
        servers: servers.filter((s) => s.members.includes(p)).map((s) => s.name),
        status: statuses[p.id] ? { id: p.id, ...statuses[p.id] } : null,
      })),
    pinned_messages: ({ serverId }) => feedOf(serverId).filter((m) => m.pinned),
    search_messages: ({ query }) => Object.values(feeds).flat().filter((m) => m.body.toLowerCase().includes(String(query).toLowerCase())),
    link_preview: ({ url }) => ({
      url,
      site_name: "Example Video",
      title: "Official launch trailer",
      description: "Two minutes of the new season, in 4K.",
      image: image("trailer", 1280, 720, "trailer.jpg"),
      direct: false,
      large_image: true,
    }),
    add_media: (bytes) => ({ hash: hex(`upload-${bytes?.length ?? 0}-${Math.random()}`, 64), size: bytes?.length ?? 0 }),
    invite: () => "beacon:invite/" + hex("invite", 120),
    sounds: () => sounds,
    current_call: () => current,
    join_call: ({ serverId }) => (current = callInfo(serverId)),
    leave_call: () => (current = null),
    call_presence: ({ serverId }) => {
      if (serverId !== squad.id) return [];
      // Our other device is in the call, and this one isn't.
      const us = scene.callElsewhere ? [{ id: me.id, name: me.name }] : [];
      return [...us, ...callPeers.map(({ id, name }) => ({ id, name }))];
    },
    audio_devices: () => ({
      inputs: [
        { id: "yeti", name: "Microphone (Blue Yeti)", is_default: true },
        { id: "headset", name: "Headset Microphone (Arctis 7)", is_default: false },
      ],
      outputs: [
        { id: "realtek", name: "Speakers (Realtek Audio)", is_default: true },
        { id: "arctis", name: "Headphones (Arctis 7)", is_default: false },
      ],
      input: null,
      output: null,
    }),
    screen_audio_supported: () => true,
    common_decoders: () => ["h264", "av1"],
    overlay_state: () => ({
      corner: "top-left",
      only_speaking: false,
      members: [
        { id: me.id, name: me.name, hue: 30, initials: "TY", photo: null, speaking: true, muted: false },
        { id: maya.id, name: maya.name, hue: 210, initials: "MA", photo: null, speaking: false, muted: false },
        { id: jonah.id, name: jonah.name, hue: 260, initials: "JO", photo: null, speaking: false, muted: true },
      ],
    }),
    reveal_backup: () => null,
    link_code: () => `beaconlink${"a7qz2".repeat(60)}`,
    qr_code: () => ({ width: 69, dark: Array.from({ length: 69 * 69 }, (_, i) => (i * 7919) % 13 < 6) }),
    our_devices: () => [
      { id: hex("pc", 64), name: "GAMING-PC", this: true, seen_ms: null, leaving: false },
      { id: hex("laptop", 64), name: "Laptop", this: false, seen_ms: now - 5 * min, leaving: false },
      { id: hex("old", 64), name: "OLD-PC", this: false, seen_ms: now - 9 * 24 * 60 * min, leaving: true },
    ],
    // Answers an empty batch after a while, like a call with no video yet.
    video_pull: () => new Promise((resolve) => setTimeout(() => resolve(new ArrayBuffer(0)), 1000)),
  };

  const handlers = new Map(); // event name -> [handler]

  window.__TAURI__ = {
    core: {
      invoke: async (cmd, args = {}) => {
        const answer = commands[cmd];
        return answer ? structuredClone(await answer(args)) : null;
      },
      convertFileSrc: (path, protocol = "asset") => `http://${protocol}.localhost/${path}`,
    },
    event: {
      listen: async (event, handler) => {
        if (!handlers.has(event)) handlers.set(event, []);
        handlers.get(event).push(handler);
        return () => {};
      },
    },
    window: {
      getCurrentWindow: () => ({
        isMinimized: async () => false,
        isMaximized: async () => false,
        minimize: async () => {},
        toggleMaximize: async () => {},
        close: async () => {},
        onResized: async () => () => {},
      }),
    },
    webviewWindow: { getCurrentWebviewWindow: () => ({}) },
  };

  // Lets shoot.js send an event as Rust would.
  window.__mockEmit = (event, payload) => {
    for (const h of handlers.get(event) ?? []) h({ payload });
  };
  window.__mockData = { me, maya, jonah, priya, deshawn, kat, squad, valorant, smp, dm, dmRequest };
})();
