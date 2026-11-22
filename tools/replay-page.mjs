// How much a page translation costs, without a guest in the way.
//
//   KOINEVM_DUMP_REQUESTS=/tmp/requests node tools/run-rootfs.sh /usr/bin/node /app.mjs
//   node tools/replay-page.mjs target/release/koinevm /tmp/requests
//
// The run writes the page requests it made, and this sends them to one translator child again and
// times each round trip: the answer is the pipe, the decode of the image and the translation, which
// is what a dispatch miss waits for.

import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";

const [bin, file] = process.argv.slice(2);
if (!bin || !file) {
  console.error("usage: node tools/replay-page.mjs <koinevm binary> <request file>");
  process.exit(2);
}
const lines = readFileSync(file, "utf8").split("\n").filter(Boolean);
const config = lines.filter((line) => line.startsWith("cfg ")).pop();
const requests = lines.filter((line) => line.startsWith("page "));

const child = spawn(bin, ["page"], { stdio: ["pipe", "pipe", "inherit"] });
let buffer = Buffer.alloc(0);
let expect = 0;
let head = null;
let pending = null;
let bytes = 0;
let count = 0;

/// One answer: a line of JSON, then the module bytes it names.
child.stdout.on("data", (chunk) => {
  buffer = buffer.length ? Buffer.concat([buffer, chunk]) : chunk;
  for (;;) {
    if (head !== null) {
      if (buffer.length < expect) return;
      buffer = buffer.subarray(expect);
      head = null;
      expect = 0;
      count += 1;
      const done = pending;
      pending = null;
      done();
      continue;
    }
    const nl = buffer.indexOf(0x0a);
    if (nl < 0) return;
    const reply = JSON.parse(buffer.subarray(0, nl).toString("utf8"));
    buffer = buffer.subarray(nl + 1);
    if (reply.bytes > 0) {
      head = reply;
      expect = reply.bytes;
      bytes += reply.bytes;
      continue;
    }
    const done = pending;
    pending = null;
    done();
  }
});

const next = () => new Promise((resolve) => (pending = resolve));
const send = (request) => child.stdin.write(request + "\n");

if (config) {
  send(config);
  await next();
}
const times = [];
for (const request of requests) {
  const at = performance.now();
  send(request);
  await next();
  times.push(performance.now() - at);
}
times.sort((a, b) => a - b);
const total = times.reduce((a, b) => a + b, 0);
const at = (q) => times[Math.min(times.length - 1, Math.floor(times.length * q))];
console.log(
  `${count} requests, ${(bytes / 1024).toFixed(0)} KiB of module: total ${total.toFixed(0)} ms, ` +
    `mean ${(total / count).toFixed(2)} ms, median ${at(0.5).toFixed(2)} ms, ` +
    `p99 ${at(0.99).toFixed(2)} ms, max ${at(1).toFixed(2)} ms`,
);
child.stdin.end();
