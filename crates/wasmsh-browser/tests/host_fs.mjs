import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, writeFileSync, appendFileSync, mkdirSync, readdirSync, statSync, lstatSync, unlinkSync, rmdirSync, chmodSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { deflateRawSync } from "node:zlib";

// Run against the final wasm-bindgen package, not a mocked WasmShell.
if (process.argv[2] === "--check-exports") {
  const module = new WebAssembly.Module(readFileSync(process.argv[3]));
  const exports = WebAssembly.Module.exports(module).map((entry) => entry.name);
  assert.ok(exports.includes("wasmshell_set_fs_callback"), "missing Host VFS setter");
  assert.ok(exports.includes("wasmshell_clear_fs_callback"), "missing Host VFS clear");
  process.exit(0);
}

function crc32(buf) {
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    crc ^= buf[i];
    for (let j = 0; j < 8; j++) {
      crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
    }
  }
  return (crc ^ 0xffffffff) >>> 0;
}

// Build a real DEFLATE-compressed ZIP archive with UTF-8 filenames (general
// purpose bit 11 = 0x0800) and no explicit directory entries, mirroring .docx.
function makeDeflatedZip(entries) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const { name, data } of entries) {
    const nameBuf = Buffer.from(name, "utf8");
    const raw = Buffer.isBuffer(data) ? data : Buffer.from(data, "utf8");
    const compressed = deflateRawSync(raw);
    const sum = crc32(raw);

    const local = Buffer.alloc(30 + nameBuf.length);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt16LE(0x0800, 6); // UTF-8 filename flag
    local.writeUInt16LE(8, 8); // DEFLATE
    local.writeUInt32LE(sum, 14);
    local.writeUInt32LE(compressed.length, 18);
    local.writeUInt32LE(raw.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    nameBuf.copy(local, 30);
    locals.push(local, compressed);

    const central = Buffer.alloc(46 + nameBuf.length);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0x0800, 8); // UTF-8 filename flag
    central.writeUInt16LE(8, 10); // DEFLATE
    central.writeUInt32LE(sum, 16);
    central.writeUInt32LE(compressed.length, 20);
    central.writeUInt32LE(raw.length, 24);
    central.writeUInt16LE(nameBuf.length, 28);
    central.writeUInt32LE(offset, 42);
    nameBuf.copy(central, 46);
    centrals.push(central);

    offset += local.length + compressed.length;
  }
  const centralBuf = Buffer.concat(centrals);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(centralBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, centralBuf, eocd]);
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
  const raw = (kind) => Buffer.from(events.flatMap((event) => event[kind] || []));
  const stdoutBytes = raw("Stdout");
  const stderrBytes = raw("Stderr");
  return {
    code: events.find((event) => Object.hasOwn(event, "Exit"))?.Exit,
    stdout: stdoutBytes.toString("utf8"),
    stderr: stderrBytes.toString("utf8"),
    stdoutBytes,
    stderrBytes,
  };
}

const shell = new WasmShell();
try {
  assert.ok(JSON.parse(shell.init(0n, "[]")).some((event) => event.Version));
  assert.equal(shell.set_fs_callback(bridge), true);

  // 1. Core disk operations
  writeFileSync(join(root, "input.txt"), "from-host\n");
  const result = run(shell, "cd /workspace; cat input.txt; printf first > output.txt; printf second >> output.txt; mkdir nested; cp output.txt nested/copy.txt; cat nested/copy.txt; rm nested/copy.txt; rmdir nested");
  assert.equal(result.code, 0, result.stderr);
  assert.equal(result.stdout, "from-host\nfirstsecond");
  assert.equal(readFileSync(join(root, "output.txt"), "utf8"), "firstsecond");
  assert.deepEqual(readdirSync(root).sort(), ["input.txt", "output.txt"]);

  // 2. Root merge (and no phantom pre-bridge /home directory)
  const rootListing = run(shell, "ls /");
  assert.equal(rootListing.code, 0, rootListing.stderr);
  assert.deepEqual(rootListing.stdout.trim().split("\n"), ["dev", "proc", "tmp", "workspace"]);

  // 3. Private /tmp isolation
  const start = calls.length;
  const temporary = run(shell, "printf private > /tmp/only-memory; cat /tmp/only-memory");
  assert.equal(temporary.stdout, "private");
  assert.equal(temporary.code, 0, temporary.stderr);
  assert.equal(calls.slice(start).some((entry) => entry[1].startsWith("/tmp")), false);

  // 4. Raw binary Uint8Array transfer
  const bytes = new Uint8Array([0, 255, 13, 10, 128, 17]);
  shell.write_file("/workspace/binary.dat", bytes);
  assert.deepEqual([...readFileSync(join(root, "binary.dat"))], [...bytes]);

  // 5. UTF-8 / Chinese directories, filenames (with spaces & special chars),
  //    variable expansion, ls -la, cat, unzip -l, unzip, printf, echo -e
  const cnDirName = "附件 目录";
  const cnDocxName = "Y3xP8BW1-模板审计工作方案 (终稿).docx";
  const cnNoteName = "说明 [v1].txt";
  const cnDirHost = join(root, cnDirName);
  mkdirSync(cnDirHost);
  writeFileSync(join(cnDirHost, cnNoteName), "审计要点：第一项\n第二项模板\n", "utf8");
  const docxBytes = makeDeflatedZip([
    { name: "word/document.xml", data: "<w:t>模板审计工作方案正文</w:t>" },
    { name: "word/_rels/document.xml.rels", data: "<Relationships/>" },
    { name: "附件/中文说明.txt", data: "压缩包内的中文说明\n" },
  ]);
  writeFileSync(join(cnDirHost, cnDocxName), docxBytes);

  const lsCn = run(shell, `XR_SESSION_ATTACHMENTS="/workspace/${cnDirName}"; ls -la "$XR_SESSION_ATTACHMENTS"`);
  assert.equal(lsCn.code, 0, lsCn.stderr);
  assert.ok(lsCn.stdout.includes(cnDocxName), lsCn.stdout);
  assert.ok(lsCn.stdout.includes(cnNoteName), lsCn.stdout);

  const catCn = run(shell, `cat "$XR_SESSION_ATTACHMENTS/${cnNoteName}"`);
  assert.equal(catCn.code, 0, catCn.stderr);
  assert.equal(catCn.stdout, "审计要点：第一项\n第二项模板\n");

  const unzipList = run(shell, `unzip -l "$XR_SESSION_ATTACHMENTS/${cnDocxName}"`);
  assert.equal(unzipList.code, 0, unzipList.stderr);
  assert.ok(unzipList.stdout.includes("word/document.xml"), unzipList.stdout);
  assert.ok(unzipList.stdout.includes("word/_rels/document.xml.rels"), unzipList.stdout);
  assert.ok(unzipList.stdout.includes("附件/中文说明.txt"), unzipList.stdout);

  const unzipExtract = run(
    shell,
    `unzip "$XR_SESSION_ATTACHMENTS/${cnDocxName}" -d "/workspace/解压输出/嵌套目录" && cat "/workspace/解压输出/嵌套目录/word/document.xml" && echo && cat "/workspace/解压输出/嵌套目录/附件/中文说明.txt"`
  );
  assert.equal(unzipExtract.code, 0, unzipExtract.stderr);
  assert.ok(unzipExtract.stdout.includes("<w:t>模板审计工作方案正文</w:t>"), unzipExtract.stdout);
  assert.ok(unzipExtract.stdout.includes("压缩包内的中文说明"), unzipExtract.stdout);
  assert.equal(
    readFileSync(join(root, "解压输出", "嵌套目录", "word", "_rels", "document.xml.rels"), "utf8"),
    "<Relationships/>"
  );

  // Variable / parameter expansions, mixed-quoted glob, echo -e, printf, sed, regex
  const shellUtf8 = run(
    shell,
    [
      `FILE="$XR_SESSION_ATTACHMENTS/${cnDocxName}"`,
      `echo -e "头部:\\t中文\\n尾部"`,
      `printf "文件:%s\\n" "\${FILE##*/}"`,
      `printf "%b\\n" "展开:\\t模板\\xe4\\xb8\\xad"`,
      `printf "%.3s\\n" "中文"`,
      `echo "\${FILE%.docx}"`,
      `WORD="模板审计"; echo "\${WORD//模板/范本}|\${#WORD}"`,
      `echo "$XR_SESSION_ATTACHMENTS"/*模板*.docx`,
      `echo "中文" | sed 's/./X/g'`,
    ].join("\n")
  );
  assert.equal(shellUtf8.code, 0, shellUtf8.stderr);
  assert.equal(
    shellUtf8.stdout,
    [
      "头部:\t中文",
      "尾部",
      `文件:${cnDocxName}`,
      "展开:\t模板中",
      "中",
      `/workspace/${cnDirName}/Y3xP8BW1-模板审计工作方案 (终稿)`,
      "范本审计|4",
      `/workspace/${cnDirName}/${cnDocxName}`,
      "XX",
      "",
    ].join("\n")
  );

  // POSIX byte precision %.2s on multi-byte UTF-8 must not panic.
  const printfPrec = run(shell, `printf "%.2s" "中文"`);
  assert.equal(printfPrec.code, 0, printfPrec.stderr);
  assert.deepEqual([...printfPrec.stdoutBytes], [...Buffer.from("中", "utf8").subarray(0, 2)]);

  // 6. Error mapping & ls diagnostic regression
  const missing = run(shell, "cat /workspace/missing");
  assert.notEqual(missing.code, 0);
  assert.match(missing.stderr, /not found|No such/i);

  // ls must preserve underlying FsError from read_dir (not swallow it into a generic message)
  shell.set_fs_callback((op, path) => {
    if (op === "stat" && path === "/workspace/denied") {
      return { ok: true, meta: { is_dir: true, is_symlink: false, size: 0, mode: 0o755 } };
    }
    if (op === "read_dir" && path === "/workspace/denied") {
      return { ok: false, error_kind: "permission_denied", error: "bridge denied listing" };
    }
    if (op === "stat" && path === "/workspace/bad-entries") {
      return { ok: true, meta: { is_dir: true, is_symlink: false, size: 0, mode: 0o755 } };
    }
    if (op === "read_dir" && path === "/workspace/bad-entries") {
      return { ok: true, entries: [{ name: "", is_dir: false, is_symlink: false }] };
    }
    return { ok: false, error_kind: "not_found", error: path };
  });
  const lsDenied = run(shell, "ls /workspace/denied");
  assert.notEqual(lsDenied.code, 0);
  assert.match(lsDenied.stderr, /cannot open directory/, lsDenied.stderr);
  assert.match(lsDenied.stderr, /permission denied: bridge denied listing/, lsDenied.stderr);

  const lsBadEntry = run(shell, "ls /workspace/bad-entries");
  assert.notEqual(lsBadEntry.code, 0);
  assert.match(lsBadEntry.stderr, /cannot open directory/, lsBadEntry.stderr);
  assert.match(lsBadEntry.stderr, /non-empty/, lsBadEntry.stderr);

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

  // 7. Clear callback returns to in-memory VFS
  shell.set_fs_callback(bridge);
  assert.equal(shell.clear_fs_callback(), true);
  const count = calls.length;
  assert.equal(run(shell, "printf memory > /local; cat /local").stdout, "memory");
  assert.equal(calls.length, count);
  console.log("Host VFS E2E passed: disk operations, root merge, tmp isolation, binary bytes, UTF-8/Chinese paths & unzip, ls diagnostics, errors, clear.");
} finally {
  shell.free();
  rmSync(root, { recursive: true, force: true });
}
