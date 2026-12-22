/**
 * Pack the spec bundle into `specs-data/bundle.bin`: a small index plus
 * independent zstd frames, so the runtime decompresses only the frame that
 * holds the spec it needs instead of all ~78 MB at every start (#228).
 *
 * Usage:
 *   npm run bundle -- <input> [output]
 *   npm run bundle -- --unpack <bundle.bin> <output.json>
 *
 * <input> is one JSON object mapping each registry key (`git`, `aws/ec2`)
 * to its spec — plain (`bundle.json`) or zstd-compressed
 * (`bundle.json.zst`). [output] defaults to ../../specs-data/bundle.bin.
 * --unpack is the way back, to compare a new extraction with what is shipped.
 *
 * Layout (all integers little-endian u32):
 *   "ISHBNDL1"
 *   index compressed length, index raw length
 *   index: one zstd frame of JSON
 *     { "version": 1,
 *       "frames": [[offset, compressedLength, rawLength], ...],
 *       "specs": { key: [frame, offset, length, names, icon|null, priority|null, hidden] } }
 *   frames: zstd frames of concatenated compact spec JSON; frame offsets are
 *   relative to the end of the index, spec offsets to the start of the
 *   decompressed frame.
 *
 * Keys are sorted, so related specs (`aws/*`) share frames. Every frame
 * records its content size and an 8 MiB window: the Rust decoder reserves
 * the declared window up front.
 */
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";

const MAGIC = Buffer.from("ISHBNDL1");
/** Measured on the 2026-11 corpus at level 22: 8 MiB frames cost +52 KB over
 * one frame; 4 MiB frames +166 KB, which no longer fits the 6 MiB binary. */
const FRAME_TARGET = 8 * 1024 * 1024;
const LEVEL = 22;

type Spec = { names?: string[] | string; icon?: string; priority?: number; hidden?: boolean };
type Entry = [number, number, number, string[], string | null, number | null, boolean];

function compress(raw: Buffer): Buffer {
  const C = zlib.constants;
  const windowLog = Math.max(10, Math.min(23, Math.ceil(Math.log2(Math.max(raw.length, 1)))));
  return zlib.zstdCompressSync(raw, {
    pledgedSrcSize: raw.length,
    params: {
      [C.ZSTD_c_compressionLevel]: LEVEL,
      [C.ZSTD_c_windowLog]: windowLog,
      [C.ZSTD_c_checksumFlag]: 1,
      [C.ZSTD_c_contentSizeFlag]: 1,
    },
  });
}

function readBundle(input: string): Record<string, Spec> {
  let bytes = fs.readFileSync(input);
  if (input.endsWith(".zst")) {
    bytes = zlib.zstdDecompressSync(bytes);
  }
  const parsed: unknown = JSON.parse(bytes.toString("utf8"));
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error(`${input}: expected one JSON object of key -> spec`);
  }
  return parsed as Record<string, Spec>;
}

export function buildBundle(specs: Record<string, Spec>): Buffer {
  const keys = Object.keys(specs).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  const frames: Buffer[] = [];
  const frameMeta: [number, number, number][] = [];
  const index: Record<string, Entry> = {};

  let pending: Buffer[] = [];
  let pendingLength = 0;
  let frameOffset = 0;
  const flush = () => {
    if (pendingLength === 0) return;
    const raw = Buffer.concat(pending, pendingLength);
    const packed = compress(raw);
    frameMeta.push([frameOffset, packed.length, raw.length]);
    frames.push(packed);
    frameOffset += packed.length;
    pending = [];
    pendingLength = 0;
  };

  for (const key of keys) {
    const spec = specs[key];
    const json = Buffer.from(JSON.stringify(spec), "utf8");
    if (pendingLength > 0 && pendingLength + json.length > FRAME_TARGET) {
      flush();
    }
    const names = spec.names === undefined ? [] : Array.isArray(spec.names) ? spec.names : [spec.names];
    index[key] = [
      frames.length,
      pendingLength,
      json.length,
      names,
      typeof spec.icon === "string" ? spec.icon : null,
      typeof spec.priority === "number" ? spec.priority : null,
      spec.hidden === true,
    ];
    pending.push(json);
    pendingLength += json.length;
  }
  flush();

  const indexRaw = Buffer.from(JSON.stringify({ version: 1, frames: frameMeta, specs: index }), "utf8");
  const indexPacked = compress(indexRaw);
  const header = Buffer.alloc(8);
  header.writeUInt32LE(indexPacked.length, 0);
  header.writeUInt32LE(indexRaw.length, 4);
  return Buffer.concat([MAGIC, header, indexPacked, ...frames]);
}

export function unpackBundle(bundle: Buffer): Record<string, Spec> {
  if (!bundle.subarray(0, MAGIC.length).equals(MAGIC)) {
    throw new Error("not a spec bundle");
  }
  const start = MAGIC.length + 8;
  const frameStart = start + bundle.readUInt32LE(MAGIC.length);
  const index = JSON.parse(zlib.zstdDecompressSync(bundle.subarray(start, frameStart)).toString("utf8")) as {
    frames: [number, number, number][];
    specs: Record<string, Entry>;
  };
  const frames = index.frames.map(([offset, length]) =>
    zlib.zstdDecompressSync(bundle.subarray(frameStart + offset, frameStart + offset + length)),
  );
  const specs = Object.entries(index.specs).map(([key, [frame, offset, length]]) => [
    key,
    JSON.parse(frames[frame].subarray(offset, offset + length).toString("utf8")) as Spec,
  ]);
  return Object.fromEntries(specs) as Record<string, Spec>;
}

function main(argv: string[]): void {
  if (argv[0] === "--unpack") {
    const [, bundle, output] = argv;
    if (!bundle || !output) {
      console.error("usage: npm run bundle -- --unpack <bundle.bin> <output.json>");
      process.exit(2);
    }
    fs.writeFileSync(output, JSON.stringify(unpackBundle(fs.readFileSync(bundle))));
    return;
  }
  const [input, output = path.resolve(process.cwd(), "../../specs-data/bundle.bin")] = argv;
  if (!input) {
    console.error("usage: npm run bundle -- <bundle.json[.zst]> [output]");
    process.exit(2);
  }
  const specs = readBundle(input);
  const bundle = buildBundle(specs);
  fs.writeFileSync(output, bundle);
  console.log(`wrote ${Object.keys(specs).length} specs, ${bundle.length} bytes -> ${output}`);
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main(process.argv.slice(2));
}
