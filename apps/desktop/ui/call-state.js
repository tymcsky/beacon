// The call's state, shared by call.js and the call-*.js scripts around it.

const CallState = {
  server: null, // server id of the call we're in
  local: { muted: false, deafened: false, camera: null, screen: null },
  peers: new Map(), // id -> { name, state, relayed, rtt, quality, unwatched: Set }
  presence: new Map(), // server id -> [{ id, name }]
  speaking: { me: false, peers: new Set() },
  joining: false,
  // Connection details on each tile, toggled from the signal bars.
  showStats: localStorage.getItem("beacon.callStats") === "1",
};

// "2.5 Mbps", for the notes under the video quality settings.
function mbps(bps) {
  return `${(bps / 1e6).toFixed(bps % 1e6 ? 1 : 0)} Mbps`;
}
