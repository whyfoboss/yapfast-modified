// Node 24+ loopback transport for the dual-stream Bun fixture. Only unfragmented
// control messages up to 64 KiB are used; media always travels over real UDP.
import { createHash } from "node:crypto";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { createServer } from "node:http";

export async function udpSocket({ socket }: { socket: { data: Function } }) {
  const udp = createSocket("udp4");
  udp.on("message", (data, peer) => socket.data(udp, data, peer.port, peer.address));
  udp.bind(0, "127.0.0.1");
  await once(udp, "listening");
  return { port: udp.address().port, send: udp.send.bind(udp) };
}

type Peer<T> = { data: T; send: (data: string) => void };
type Socket<T> = {
  open(ws: Peer<T>): void;
  message(ws: Peer<T>, raw: string): void;
  close(ws: Peer<T>): void;
};

export async function serve<T>({ websocket }: { websocket: Socket<T>; [key: string]: unknown }) {
  const server = createServer((_, res) => res.writeHead(404).end());
  server.on("upgrade", (req, socket) => {
    const key = req.headers["sec-websocket-key"];
    if (!key || !req.url?.startsWith("/voice")) return socket.destroy();
    const accept = createHash("sha1").update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    const ws = {
      data: {} as T,
      send(text: string) {
        const body = Buffer.from(text);
        const n = body.length;
        socket.write(Buffer.concat([Buffer.from(n < 126 ? [129, n] : [129, 126, n >> 8, n & 255]), body]));
      },
    };
    let pending = Buffer.alloc(0);
    socket.on("close", () => websocket.close(ws));
    socket.on("error", () => socket.destroy());
    socket.on("data", chunk => {
      pending = Buffer.concat([pending, chunk]);
      while (pending.length >= 6) {
        const n = pending[1]! & 127;
        if (pending[0] !== 129 || !(pending[1]! & 128) || n === 127) return socket.destroy();
        const size = n === 126 ? pending.readUInt16BE(2) : n;
        const pos = n === 126 ? 8 : 6;
        if (pending.length < size + pos) return;
        const data = pending.subarray(pos, pos + size);
        for (let i = 0; i < size; i++) data[i] ^= pending[pos - 4 + (i % 4)]!;
        pending = pending.subarray(pos + size);
        websocket.message(ws, data.toString());
      }
    });
    websocket.open(ws);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return { port: (server.address() as { port: number }).port };
}
