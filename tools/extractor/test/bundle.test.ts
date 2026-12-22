import assert from "node:assert/strict";
import test from "node:test";
import zlib from "node:zlib";

import { buildBundle, unpackBundle } from "../bundle.js";

test("bundle round-trips every spec and its root metadata", () => {
  const specs = {
    git: { names: ["git"], description: "vcs" },
    "aws/ec2": { names: ["ec2"], options: [{ names: ["--dry-run"] }] },
    R: { names: ["R", "Rscript"], icon: "📈", priority: 80 },
    export: { names: ["export"], hidden: true },
  };
  const bundle = buildBundle(specs);
  assert.equal(bundle.subarray(0, 8).toString(), "ISHBNDL1");
  const indexLength = bundle.readUInt32LE(8);
  const indexRaw = bundle.readUInt32LE(12);
  const indexBytes = zlib.zstdDecompressSync(bundle.subarray(16, 16 + indexLength));
  assert.equal(indexBytes.length, indexRaw);
  const index = JSON.parse(indexBytes.toString("utf8"));
  assert.equal(index.version, 1);
  const framesStart = 16 + indexLength;
  const frames = index.frames.map(([offset, compressed, raw]: number[]) => {
    const frame = zlib.zstdDecompressSync(
      bundle.subarray(framesStart + offset, framesStart + offset + compressed),
    );
    assert.equal(frame.length, raw);
    return frame;
  });
  assert.deepEqual(Object.keys(index.specs), ["R", "aws/ec2", "export", "git"]);
  for (const [key, spec] of Object.entries(specs)) {
    const [frame, offset, length, names, icon, priority, hidden] = index.specs[key];
    const json = frames[frame].subarray(offset, offset + length).toString("utf8");
    assert.deepEqual(JSON.parse(json), spec);
    assert.deepEqual(names, spec.names);
    assert.equal(icon, "icon" in spec ? spec.icon : null);
    assert.equal(priority, "priority" in spec ? spec.priority : null);
    assert.equal(hidden, "hidden" in spec);
  }
  assert.deepEqual(unpackBundle(bundle), specs);
});
