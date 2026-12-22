// Shared protocol v1 video path. Audio, clock sync and input belong to the device.
const FLAG_KEY = 1;
const FLAG_REFINE = 2;
const MAX_DECODE_QUEUE = 2;

async function pickConfig(codec: string, width: number, height: number): Promise<VideoDecoderConfig | null> {
  for (const hardwareAcceleration of ["prefer-hardware", "no-preference"] as const) {
    const config: VideoDecoderConfig = { codec, codedWidth: width, codedHeight: height, optimizeForLatency: true, hardwareAcceleration };
    const result = await VideoDecoder.isConfigSupported(config).catch(() => null);
    if (result?.supported) return config;
  }
  return null;
}

export function videoPlayer(
  canvas: HTMLCanvasElement,
  send: (text: string) => void,
  show: (text: string) => void,
  arrival?: (timestamp: number) => void,
  decoded?: (timestamp: number) => void,
) {
  const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true })!;
  const stats = { decoded: 0, chunks: 0, keyframes: 0, skipped: 0 };
  const sharpening = new Set<number>();
  const utf8 = new TextDecoder();
  let decoder: VideoDecoder | undefined;
  let waitingForKey = true;
  let generation = 0;

  function close(): void {
    generation++;
    if (decoder && decoder.state !== "closed") decoder.close();
    decoder = undefined;
    waitingForKey = true;
    sharpening.clear();
  }

  async function configure(codec: string, width: number, height: number): Promise<void> {
    close();
    const mine = generation;
    canvas.width = width;
    canvas.height = height;
    const config = await pickConfig(codec, width, height);
    if (mine !== generation) return;
    if (config === null) {
      show(`This browser cannot decode ${codec} at ${width}x${height}.`);
      return;
    }
    decoder = new VideoDecoder({
      output: (frame) => {
        try {
          if (mine !== generation) return;
          ctx.drawImage(frame, 0, 0);
          if (!sharpening.delete(frame.timestamp)) decoded?.(frame.timestamp);
          stats.decoded++;
          show("");
        } finally {
          frame.close();
        }
      },
      error: (e) => {
        if (mine === generation) show(`Video error: ${e.message}`);
      },
    });
    decoder.configure(config);
    // The original keyframe may have arrived while probing decoder support.
    send("keyframe");
  }

  function receive(data: ArrayBuffer, onTime?: (client: number, server: number) => void): void {
    const bytes = new Uint8Array(data);
    if (bytes[0] === 1) {
      const msg = JSON.parse(utf8.decode(bytes.subarray(1)));
      if (msg.type === "time") onTime?.(msg.client, msg.server_us);
      if (msg.type === "config") void configure(msg.codec, msg.width, msg.height);
      return;
    }
    if (bytes[0] !== 0 || bytes.length <= 10 || decoder?.state !== "configured") return;
    const key = bytes[1] === FLAG_KEY;
    const refine = bytes[1] === FLAG_REFINE;
    if (!key && decoder.decodeQueueSize >= MAX_DECODE_QUEUE) {
      if (!waitingForKey) send("keyframe");
      waitingForKey = true;
    }
    if (waitingForKey && !key) {
      stats.skipped++;
      return;
    }
    waitingForKey = false;
    const timestamp = Number(new DataView(data).getBigUint64(2, true));
    stats.chunks++;
    if (refine) sharpening.add(timestamp);
    else arrival?.(timestamp);
    if (key) stats.keyframes++;
    decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp, data: bytes.subarray(10) }));
  }

  return { close, receive, stats };
}
