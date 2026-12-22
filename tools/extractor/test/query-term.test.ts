import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

test("query terms are kept, and a function trigger costs no generator", () => {
  const testDir = dirname(fileURLToPath(import.meta.url));
  const out = mkdtempSync(join(tmpdir(), "insh-extractor-query-"));
  try {
    const run = spawnSync(process.execPath, ["--import", "tsx", "extract.ts"], {
      cwd: join(testDir, ".."),
      env: { ...process.env, SRC: join(testDir, "fixtures"), OUT: out },
      encoding: "utf8",
      timeout: 60_000,
    });
    assert.equal(run.status, 0, run.stderr);
    const spec = JSON.parse(readFileSync(join(out, "extras", "query-term.json"), "utf8"));
    const [arg] = spec.args;
    assert.deepEqual(
      arg.generators.map((g: any) => [g.input.argv[1], g.query_term]),
      [["a\nb", ","], ["c", undefined]],
    );
    assert.deepEqual(arg.suggestions, [{ name: "secret", hidden: true }, { name: "shown" }]);
  } finally {
    rmSync(out, { recursive: true, force: true });
  }
});
