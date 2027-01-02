export {};

const RECONNECT_MS = 1000;
const HOLD_MS = 500;
const MOVE_PX = 10;

const canvas = document.getElementById("screen") as HTMLCanvasElement;
const statusBox = document.getElementById("status") as HTMLDivElement;
const full = document.getElementById("full") as HTMLButtonElement;
const params = new URLSearchParams(location.search);
const token = params.get("t") ?? localStorage.getItem("yuxta-token") ?? "";
if (params.get("t")) {
  localStorage.setItem("yuxta-token", token);
  history.replaceState(null, "", "/");
}

full.addEventListener("click", () => {
  document.documentElement.requestFullscreen({ navigationUI: "hide" }).catch(() => undefined);
});
document.addEventListener("fullscreenchange", () => {
  full.hidden = document.fullscreenElement !== null;
});

function show(text: string): void {
  statusBox.textContent = text;
  statusBox.hidden = text === "";
}

const { videoPlayer } = await import(`./decoder.js?t=${encodeURIComponent(token)}`).catch((error) => {
  show("Could not load the video player. Open the latest link or QR code from the host.");
  throw error;
}) as typeof import("./decoder.js");
function measure(samples: number[], timestamp: number): void {
  if (!Number.isNaN(clock.offsetMs)) samples.push(performance.now() + clock.offsetMs - timestamp / 1000);
}
const player = videoPlayer(canvas, send, show, t => measure(arrivals, t), t => measure(latencies, t));
const stats = Object.assign(player.stats, { latency: "", screenOn: false });
const SYNC_MS = 2000;
const REPORT_MS = 5000;
const clock = { offsetMs: NaN, rttMs: Infinity, samples: [] as { offsetMs: number; rttMs: number }[] };
let latencies: number[] = [];
let arrivals: number[] = [];

function onTime(clientMs: number, serverUs: number): void {
  const rttMs = performance.now() - clientMs;
  clock.samples.push({ offsetMs: serverUs / 1000 - (clientMs + rttMs / 2), rttMs });
  if (clock.samples.length > 10) clock.samples.shift();
  const best = clock.samples.reduce((a, b) => (b.rttMs < a.rttMs ? b : a));
  clock.offsetMs = best.offsetMs;
  clock.rttMs = best.rttMs;
}

function percentile(sorted: number[], p: number): number {
  return sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))];
}

setInterval(() => send(`t ${performance.now()}`), SYNC_MS);
setInterval(() => {
  if (latencies.length === 0) return;
  const sorted = latencies.sort((a, b) => a - b);
  const arrived = arrivals.sort((a, b) => a - b);
  const msg = `l ${percentile(sorted, 0.5).toFixed(2)} ${percentile(sorted, 0.95).toFixed(2)} ${clock.rttMs.toFixed(2)} ${sorted.length} ${percentile(arrived, 0.5).toFixed(2)}`;
  stats.latency = msg;
  send(msg);
  latencies = [];
  arrivals = [];
}, REPORT_MS);
(globalThis as unknown as { yuxta: typeof stats }).yuxta = stats;

let socket: WebSocket | null = null;

// Keeps the device's screen on while it shows the monitor. The browser
// drops the lock whenever the page is hidden, so take it again on return.
let wakeLock: WakeLockSentinel | null = null;

async function keepScreenOn(): Promise<void> {
  if (!("wakeLock" in navigator) || document.visibilityState !== "visible") return;
  if (wakeLock !== null && !wakeLock.released) return;
  try {
    wakeLock = await navigator.wakeLock.request("screen");
    stats.screenOn = true;
    wakeLock.addEventListener("release", () => (stats.screenOn = false));
  } catch {
    wakeLock = null;
  }
}

function letScreenSleep(): void {
  void wakeLock?.release();
  wakeLock = null;
}

document.addEventListener("visibilitychange", () => {
  if (socket?.readyState === WebSocket.OPEN) void keepScreenOn();
});

const utf8 = new TextEncoder();
function send(msg: string): void {
  if (socket?.readyState !== WebSocket.OPEN) return;
  // v1 control tag (1) followed by UTF-8.
  socket.send(utf8.encode("\x01" + msg));
}

const settings = document.getElementById("settings") as HTMLDetailsElement;
const mouse = document.getElementById("mouse") as HTMLSelectElement;
const deviceName = document.getElementById("name") as HTMLInputElement;
function cleanName(value: string): string {
  // At most 32 Unicode scalars fit even if every scalar uses four bytes.
  return Array.from(value.replace(/[\x00-\x1f\x7f-\x9f]/g, "").trim()).slice(0, 32).join("") || "Browser";
}
const platform = navigator.userAgent.match(/\(([^)]+)\)/)?.[1] || navigator.platform;
const name = cleanName(params.get("device") ?? localStorage.getItem("yuxta-device") ?? platform);
deviceName.value = name;
if (params.has("device")) localStorage.setItem("yuxta-device", name);
document.getElementById("device")!.onsubmit = (e) => {
  e.preventDefault();
  localStorage.setItem("yuxta-device", cleanName(deviceName.value));
  location.replace("/");
};

const numberValue = (id: string) => (document.getElementById(id) as HTMLInputElement).valueAsNumber;
document.getElementById("quality")!.onsubmit = (e) => {
  e.preventDefault();
  send(`q ${numberValue("bitrate")} ${numberValue("scale")} ${numberValue("fps")}`);
  settings.open = false;
  canvas.focus();
};

// Audio frames contain 10 ms of signed little-endian stereo PCM. Start on
// a user gesture and cap the schedule so stale audio never builds up.
const sound = document.getElementById("audio") as HTMLButtonElement;
let audio: AudioContext | undefined;
let nextSample = 0;
sound.onclick = async () => {
  audio ??= new AudioContext({ latencyHint: "interactive" });
  if (audio.state === "running" && sound.textContent === "Mute") {
    await audio.suspend();
    sound.textContent = "Enable sound";
  } else {
    await audio.resume();
    sound.textContent = "Mute";
  }
};

function playAudio(frame: DataView): void {
  if (frame.byteLength !== 9 + 480 * 4) return;
  sound.hidden = false;
  if (audio?.state !== "running" || nextSample > audio.currentTime + 0.12) return;
  const buffer = audio.createBuffer(2, 480, 48000);
  for (let ch = 0; ch < 2; ch++) {
    const samples = buffer.getChannelData(ch);
    for (let i = 0; i < samples.length; i++) samples[i] = frame.getInt16(9 + i * 4 + ch * 2, true) / 32768;
  }
  const source = audio.createBufferSource();
  source.buffer = buffer;
  source.connect(audio.destination);
  if (nextSample <= audio.currentTime) nextSample = audio.currentTime + 0.025;
  source.start(nextSample);
  nextSample += buffer.duration;
}

// Physical key codes for shortcuts and navigation. Unmodified text goes
// through Unicode instead, including text committed by a mobile IME.
const codes: Record<string, number> = {
  Escape: 1, Minus: 12, Equal: 13, Backspace: 14, Tab: 15, BracketLeft: 26, BracketRight: 27,
  Enter: 28, ControlLeft: 29, Semicolon: 39, Quote: 40, Backquote: 41, ShiftLeft: 42, Backslash: 43,
  Comma: 51, Period: 52, Slash: 53, ShiftRight: 54, AltLeft: 56, Space: 57, NumpadEnter: 96,
  ControlRight: 97, AltRight: 100, Home: 102, ArrowUp: 103, PageUp: 104, ArrowLeft: 105,
  ArrowRight: 106, End: 107, ArrowDown: 108, PageDown: 109, Insert: 110, Delete: 111,
  MetaLeft: 125, MetaRight: 126, ContextMenu: 127,
};
for (const [row, start] of [["QWERTYUIOP", 16], ["ASDFGHJKL", 30], ["ZXCVBNM", 44]] as const) {
  Array.from(row).forEach((letter, i) => codes["Key" + letter] = start + i);
}
for (let i = 1; i <= 10; i++) codes["Digit" + (i % 10)] = i + 1;
for (let i = 1; i <= 12; i++) codes["F" + i] = i <= 10 ? i + 58 : i + 76;

function tap(code: number): void {
  send(`k ${code} 1`);
  send(`k ${code} 0`);
}

const typing = document.getElementById("typing") as HTMLInputElement;
typing.oninput = (e) => {
  if ((e as InputEvent).isComposing) return;
  for (const ch of typing.value) send("text " + ch);
  typing.value = "";
};
typing.onkeydown = (e) => {
  if (e.isComposing) return;
  if (e.key === "Enter" || e.key === "Backspace") {
    e.preventDefault();
    tap(e.key === "Enter" ? 28 : 14);
  }
};
for (const key of document.querySelectorAll<HTMLButtonElement>("[data-key]")) {
  key.onclick = () => tap(Number(key.dataset.key));
}

const pressedKeys = new Set<number>();
canvas.onkeydown = (e) => {
  if (e.isComposing) return;
  if (!e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey && Array.from(e.key).length === 1) {
    e.preventDefault();
    send("text " + e.key);
    return;
  }
  const code = codes[e.code];
  if (!code) return;
  e.preventDefault();
  if (!pressedKeys.has(code)) send(`k ${code} 1`);
  pressedKeys.add(code);
};
canvas.onkeyup = (e) => {
  const code = codes[e.code];
  if (pressedKeys.delete(code)) {
    e.preventDefault();
    send(`k ${code} 0`);
  }
};
function releaseKeys(): void {
  for (const code of pressedKeys) send(`k ${code} 0`);
  pressedKeys.clear();
}
canvas.onblur = releaseKeys;
window.addEventListener("blur", releaseKeys);

function videoPoint(clientX: number, clientY: number): [number, number] {
  const r = canvas.getBoundingClientRect();
  const scale = Math.min(r.width / canvas.width, r.height / canvas.height);
  const w = canvas.width * scale;
  const h = canvas.height * scale;
  const x = (clientX - r.left - (r.width - w) / 2) / w;
  const y = (clientY - r.top - (r.height - h) / 2) / h;
  return [Math.min(1, Math.max(0, x)), Math.min(1, Math.max(0, y))];
}

function videoPixelsPerCssPixel(): number {
  const r = canvas.getBoundingClientRect();
  return canvas.width / (canvas.width * Math.min(r.width / canvas.width, r.height / canvas.height));
}

function moveTo(clientX: number, clientY: number): void {
  const [x, y] = videoPoint(clientX, clientY);
  send(`m ${x.toFixed(5)} ${y.toFixed(5)}`);
}

type Mode = "idle" | "pending" | "drag" | "held" | "scroll";
let mode: Mode = "idle";
let start = { x: 0, y: 0 };
let last = { x: 0, y: 0 };
let holdTimer = 0;

function centroid(touches: TouchList): { x: number; y: number } {
  let x = 0;
  let y = 0;
  for (const t of Array.from(touches)) {
    x += t.clientX;
    y += t.clientY;
  }
  return { x: x / touches.length, y: y / touches.length };
}

canvas.addEventListener("touchstart", (e) => {
  e.preventDefault();
  if (penActive) return;
  void keepScreenOn();
  clearTimeout(holdTimer);
  if (e.touches.length === 1 && mode === "idle") {
    const t = e.touches[0];
    start = { x: t.clientX, y: t.clientY };
    mode = "pending";
    moveTo(t.clientX, t.clientY);
    holdTimer = window.setTimeout(() => {
      if (mode !== "pending") return;
      send("d r");
      send("u r");
      mode = "held";
    }, HOLD_MS);
  } else if (e.touches.length === 2) {
    if (mode === "drag") send("u l");
    mode = "scroll";
    last = centroid(e.touches);
  }
}, { passive: false });

canvas.addEventListener("touchmove", (e) => {
  e.preventDefault();
  if (mode === "scroll" && e.touches.length >= 2) {
    const c = centroid(e.touches);
    const k = videoPixelsPerCssPixel();
    send(`s ${((last.x - c.x) * k).toFixed(2)} ${((last.y - c.y) * k).toFixed(2)}`);
    last = c;
    return;
  }
  if (e.touches.length !== 1) return;
  const t = e.touches[0];
  if (mode === "pending" && Math.hypot(t.clientX - start.x, t.clientY - start.y) > MOVE_PX) {
    clearTimeout(holdTimer);
    send("d l");
    mode = "drag";
  }
  if (mode === "drag") moveTo(t.clientX, t.clientY);
}, { passive: false });

function touchEnd(e: TouchEvent): void {
  e.preventDefault();
  if (e.touches.length > 0) return;
  clearTimeout(holdTimer);
  if (mode === "pending") {
    send("d l");
    send("u l");
  } else if (mode === "drag") {
    send("u l");
  }
  mode = "idle";
}
canvas.addEventListener("touchend", touchEnd, { passive: false });
canvas.addEventListener("touchcancel", touchEnd, { passive: false });

function mousePosition(e: PointerEvent): void {
  if (mouse.value === "absolute") moveTo(e.clientX, e.clientY);
  else if (e.type === "pointermove") send(`r ${e.movementX} ${e.movementY}`);
}

let penActive = false;
function pen(e: PointerEvent, down: boolean): void {
  penActive = down;
  const [x, y] = videoPoint(e.clientX, e.clientY);
  send(`p ${x} ${y} ${down ? e.pressure : 0} ${Math.round(e.tiltX)} ${Math.round(e.tiltY)} ${down ? 1 : 0}`);
}

canvas.addEventListener("pointermove", (e) => {
  if (e.pointerType === "mouse") mousePosition(e);
  if (e.pointerType === "pen" && penActive) pen(e, true);
});
canvas.addEventListener("pointerdown", (e) => {
  settings.open = false;
  canvas.focus({ preventScroll: true });
  if (e.pointerType === "touch") return;
  canvas.setPointerCapture(e.pointerId);
  if (e.pointerType === "pen") {
    e.preventDefault();
    pen(e, true);
  } else if (e.pointerType === "mouse") {
    mousePosition(e);
    send(e.button === 2 ? "d r" : "d l");
  }
});
function pointerEnd(e: PointerEvent): void {
  if (e.pointerType === "pen") pen(e, false);
  if (e.pointerType === "mouse") {
    if (e.type === "pointercancel") {
      send("u l");
      send("u r");
    } else send(e.button === 2 ? "u r" : "u l");
  }
}
canvas.addEventListener("pointerup", pointerEnd);
canvas.addEventListener("pointercancel", pointerEnd);
canvas.addEventListener("wheel", (e) => {
  e.preventDefault();
  const k = videoPixelsPerCssPixel();
  send(`s ${(e.deltaX * k).toFixed(2)} ${(e.deltaY * k).toFixed(2)}`);
}, { passive: false });
canvas.addEventListener("contextmenu", (e) => e.preventDefault());

function connect(): void {
  if (!("VideoDecoder" in window)) {
    show("This browser cannot decode video with WebCodecs. Use Chrome, Edge or Safari 16.4 or newer, over https.");
    return;
  }
  const ws = new WebSocket(`wss://${location.host}/ws?t=${encodeURIComponent(token)}&v=1`);
  socket = ws;
  clock.samples = [];
  ws.addEventListener("open", () => {
    send(`hello 1 ${name}`);
    send(`t ${performance.now()}`);
    void keepScreenOn();
  });
  ws.binaryType = "arraybuffer";
  ws.onmessage = (event) => {
    const bytes = new Uint8Array(event.data);
    if (bytes[0] === 2) return playAudio(new DataView(event.data));
    player.receive(event.data, onTime);
  };
  ws.onclose = (event) => {
    player.close();
    pressedKeys.clear();
    clearTimeout(holdTimer);
    mode = "idle";
    penActive = false;
    letScreenSleep();
    if (event.code === 4004) {
      show("This session could not accept the viewer protocol. Open the latest link from the host.");
      return;
    }
    if (event.code === 4003) {
      show("The device limit has been reached. Disconnect a viewer, then reload.");
      return;
    }
    if (event.code === 4001) {
      show("This link has expired. Open the new link or QR code that `yuxta up` shows.");
      return;
    }
    if (event.code === 4002) {
      show("Another device took over. Reload this page to take it back.");
      return;
    }
    show("Reconnecting...");
    setTimeout(connect, RECONNECT_MS);
  };
}

connect();
