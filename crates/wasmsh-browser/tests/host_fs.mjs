import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, writeFileSync, appendFileSync, mkdirSync, readdirSync, statSync, lstatSync, unlinkSync, rmdirSync, chmodSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

// Run against the final wasm-bindgen package, not a mocked WasmShell.
if (process.argv[2] === "--check-exports") {
  const module = new WebAssembly.Module(readFileSync(process.argv[3]));
  const exports = WebAssembly.Module.exports(module).map((entry) => entry.name);
  assert.ok(exports.includes("wasmshell_set_fs_callback"), "missing Host VFS setter");
  assert.ok(exports.includes("wasmshell_clear_fs_callback"), "missing Host VFS clear");
  process.exit(0);
}
const packageRoot = resolve(process.argv[2] || "target/host-vfs/bundler");
const { WasmShell } = await import(pathToFileURL(join(packageRoot, "wasmsh_browser.js")));
const root = mkdtempSync(join(tmpdir(), "wasmsh-host-vfs-"));
const calls = [];
const errors = { ENOENT: "not_found", EEXIST: "already_exists", ENOTDIR: "not_a_dir", EISDIR: "is_a_dir", EACCES: "permission_denied", EPERM: "permission_denied" };
function metadata(info) {
  return { is_dir: info.isDirectory(), is_symlink: info.isSymbolicLink(), size: info.size, mode: info.mode & 0o777 };
}
function bridge(op, path, arg, data) {
  assert.equal(typeof arg, "string");
  assert.ok(data instanceof Uint8Array);
  calls.push([op, path, arg, data.length]);
  if (path !== "/" && path !== "/workspace" && !path.startsWith("/workspace/")) return { ok: false, error_kind: "not_found", error: path };
  if (path === "/") {
    if (op === "read_dir") return { ok: true, entries: [{ name: "workspace", is_dir: true, is_symlink: false }] };
    return { ok: true, meta: { is_dir: true, is_symlink: false, size: 0, mode: 0o555 } };
  }
  const host = join(root, path.slice("/workspace".length));
  try {
    switch (op) {
      case "stat": return { ok: true, meta: metadata(statSync(host)) };
      case "lstat": return { ok: true, meta: metadata(lstatSync(host)) };
      case "read_dir": return { ok: true, entries: readdirSync(host, { withFileTypes: true }).map((item) => ({ name: item.name, is_dir: item.isDirectory(), is_symlink: item.isSymbolicLink() })) };
      case "read_file": return { ok: true, data: new Uint8Array(readFileSync(host)) };
      case "write_file": writeFileSync(host, data, { flag: arg === "create_new" ? "wx" : "w" }); break;
      case "append_file": appendFileSync(host, data); break;
      case "create_dir": mkdirSync(host); break;
      case "remove_file": unlinkSync(host); break;
      case "remove_dir": rmdirSync(host); break;
      case "set_mode": chmodSync(host, Number(arg)); break;
      default: return { ok: false, error_kind: "not_supported", error: op };
    }
    return { ok: true };
  } catch (error) {
    return { ok: false, error_kind: errors[error.code] || "io", error: error.message };
  }
}
function run(shell, command) {
  const events = JSON.parse(shell.exec(command));
  const text = (kind) => Buffer.from(events.flatMap((event) => event[kind] || [])).toString("utf8");
  return { code: events.find((event) => Object.hasOwn(event, "Exit"))?.Exit, stdout: text("Stdout"), stderr: text("Stderr") };
}
const shell = new WasmShell();
try {
  assert.ok(JSON.parse(shell.init(0n, "[]")).some((event) => event.Version));
  assert.equal(shell.set_fs_callback(bridge), true);
  writeFileSync(join(root, "input.txt"), "from-host\n");
  const result = run(shell, "cd /workspace; cat input.txt; printf first > output.txt; printf second >> output.txt; mkdir nested; cp output.txt nested/copy.txt; cat nested/copy.txt; rm nested/copy.txt; rmdir nested");
  assert.equal(result.code, 0, result.stderr);
  assert.equal(result.stdout, "from-host\nfirstsecond");
  assert.equal(readFileSync(join(root, "output.txt"), "utf8"), "firstsecond");
  assert.deepEqual(readdirSync(root).sort(), ["input.txt", "output.txt"]);
  const rootListing = run(shell, "ls /");
  assert.equal(rootListing.code, 0, rootListing.stderr);
  assert.match(rootListing.stdout, /workspace/);
  assert.match(rootListing.stdout, /tmp/);
  const start = calls.length;
  const temporary = run(shell, "printf private > /tmp/only-memory; cat /tmp/only-memory");
  assert.equal(temporary.stdout, "private");
  assert.equal(temporary.code, 0, temporary.stderr);
  assert.equal(calls.slice(start).some((entry) => entry[1].startsWith("/tmp")), false);
  const bytes = new Uint8Array([0, 255, 13, 10, 128, 17]);
  shell.write_file("/workspace/binary.dat", bytes);
  assert.deepEqual([...readFileSync(join(root, "binary.dat"))], [...bytes]);
  const missing = run(shell, "cat /workspace/missing");
  assert.notEqual(missing.code, 0);
  assert.match(missing.stderr, /not found|No such/i);
  for (const [kind, prefix] of [
    ["not_found", "not found"], ["already_exists", "already exists"],
    ["not_a_dir", "not a directory"], ["is_a_dir", "is a directory"],
    ["permission_denied", "permission denied"], ["not_supported", "not supported"],
    ["io", "io error"],
  ]) {
    shell.set_fs_callback(() => ({ ok: false, error_kind: kind, error: "sentinel" }));
    const reply = shell.read_file("/workspace/error");
    assert.ok(reply.includes(prefix + ": sentinel"), reply);
  }
  shell.set_fs_callback(bridge);
  assert.equal(shell.clear_fs_callback(), true);
  const count = calls.length;
  assert.equal(run(shell, "printf memory > /local; cat /local").stdout, "memory");
  assert.equal(calls.length, count);
  console.log("Host VFS E2E passed: disk operations, root merge, tmp isolation, binary bytes, errors, clear.");
} finally {
  shell.free();
  rmSync(root, { recursive: true, force: true });
}
