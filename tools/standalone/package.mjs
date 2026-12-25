import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync,
  createWriteStream,
  linkSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { join, relative, resolve } from "node:path";
import { pipeline } from "node:stream/promises";
import { createGzip, gzipSync } from "node:zlib";

const [sourceArg, outputArg] = process.argv.slice(2);
if (!sourceArg || !outputArg) {
  throw new Error("usage: package.mjs <target-package-root> <output-directory>");
}

const repoRoot = resolve(import.meta.dirname, "../..");
const sourceRoot = resolve(sourceArg);
const outputRoot = resolve(outputArg);
const cargoToml = readFileSync(join(repoRoot, "Cargo.toml"), "utf8");
const version = cargoToml.match(/^version\s*=\s*"([^"]+)"/m)?.[1];
if (!version) throw new Error("could not read workspace version from Cargo.toml");
const toolVersions = readFileSync(join(repoRoot, "tools/standalone/versions.env"), "utf8");

// A release tag must match the packaged version, otherwise the uploaded asset
// name and VERSION file silently disagree with the tag/release. A pre-release
// suffix (e.g. `v0.8.0-rc1`) is allowed; the base version must still match.
const refName = process.env.GITHUB_REF_NAME || "";
if (/^v\d/.test(refName) && refName !== `v${version}` && !refName.startsWith(`v${version}-`)) {
  throw new Error(
    `release tag ${refName} does not match package version v${version}`,
  );
}

const commit = process.env.GITHUB_SHA || execFileSync("git", ["rev-parse", "HEAD"], { cwd: repoRoot, encoding: "utf8" }).trim();
const shortCommit = commit.slice(0, 12);
const artifactName = `wasmsh-standalone-${version}-${shortCommit}`;
const artifactRoot = join(outputRoot, artifactName);
const archivePath = join(outputRoot, `${artifactName}.tar.gz`);

rmSync(artifactRoot, { recursive: true, force: true });
rmSync(archivePath, { force: true });
mkdirSync(artifactRoot, { recursive: true });

for (const target of ["web", "nodejs", "bundler"]) {
  copyTree(join(sourceRoot, target), join(artifactRoot, target));
}
mkdirSync(join(artifactRoot, "host"), { recursive: true });
copyFileSync(
  join(repoRoot, "tools/standalone/node-external-host.mjs"),
  join(artifactRoot, "host/node-external-host.mjs"),
);
copyFileSync(
  join(repoRoot, "tools/standalone/node-external-host.d.ts"),
  join(artifactRoot, "host/node-external-host.d.ts"),
);
copyFileSync(
  join(repoRoot, "tools/standalone/node-network-host.mjs"),
  join(artifactRoot, "host/node-network-host.mjs"),
);
copyFileSync(
  join(repoRoot, "tools/standalone/node-network-host.d.ts"),
  join(artifactRoot, "host/node-network-host.d.ts"),
);
for (const file of ["LICENSE", "SUPPORTED.md", "SKILL.md"]) {
  copyFileSync(join(repoRoot, file), join(artifactRoot, file));
}
copyFileSync(join(repoRoot, "tools/standalone/README.md"), join(artifactRoot, "README.md"));
writeFileSync(join(artifactRoot, "VERSION"), `${version}\n`);

function commandVersion(command, args) {
  try {
    return execFileSync(command, args, { encoding: "utf8" }).trim();
  } catch {
    return "unavailable";
  }
}

function pinnedVersion(name) {
  return toolVersions.match(new RegExp(`^${name}=([^\\r\\n]+)$`, "m"))?.[1] || "unknown";
}

function packageFiles(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const path = join(directory, entry.name);
    return entry.isDirectory() ? packageFiles(path) : [path];
  });
}

const targetManifest = {};
const targetWasmPaths = {};
for (const target of ["web", "nodejs", "bundler"]) {
  const files = packageFiles(join(artifactRoot, target));
  const wasm = files.find((file) => file.endsWith(".wasm"));
  const bytes = readFileSync(wasm);
  targetWasmPaths[target] = wasm;
  targetManifest[target] = {
    wasm: relative(artifactRoot, wasm).replaceAll("\\", "/"),
    bytes: bytes.length,
    gzip_bytes: gzipSync(bytes, { level: 9 }).length,
    sha256: sha256(wasm),
  };
}

const canonicalSha = targetManifest.web.sha256;
for (const target of ["nodejs", "bundler"]) {
  if (targetManifest[target].sha256 !== canonicalSha) {
    throw new Error(
      `target ${target} WASM SHA-256 differs from web; cannot deduplicate archive`,
    );
  }
}

writeFileSync(
  join(artifactRoot, "build-manifest.json"),
  `${JSON.stringify(
    {
      schema_version: 1,
      artifact: artifactName,
      version,
      commit,
      ref: process.env.GITHUB_REF_NAME || "local",
      run_id: process.env.GITHUB_RUN_ID || null,
      target: "wasm32-unknown-unknown",
      profile: "dist",
      features: ["default", "browser-core"],
      tools: {
        rustc: commandVersion("rustc", ["--version"]),
        wasm_pack: commandVersion(process.env.WASM_PACK_BIN || "wasm-pack", ["--version"]),
        wasm_bindgen_cli: commandVersion(process.env.WASM_BINDGEN_BIN || "wasm-bindgen", ["--version"]),
        wasm_opt: commandVersion(process.env.WASM_OPT_BIN || "wasm-opt", ["--version"]),
        binaryen_version: pinnedVersion("BINARYEN_VERSION"),
        node: process.version,
        npm: commandVersion("npm", ["--version"]),
      },
      targets: targetManifest,
      python_runtime_included: false,
      pyodide_runtime_included: false,
    },
    null,
    2,
  )}\n`,
);

function sha256(path) {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

function pinnedInt(name) {
  const raw = pinnedVersion(name);
  const value = Number.parseInt(raw, 10);
  if (!Number.isFinite(value) || value <= 0) {
    throw new Error(`invalid numeric ${name} in tools/standalone/versions.env: ${raw}`);
  }
  return value;
}

const checksumFiles = packageFiles(artifactRoot)
  .filter((file) => file !== join(artifactRoot, "SHA256SUMS"))
  .sort();
writeFileSync(
  join(artifactRoot, "SHA256SUMS"),
  checksumFiles
    .map((file) => `${sha256(file)}  ${relative(artifactRoot, file).replaceAll("\\", "/")}`)
    .join("\n") + "\n",
);

// Deduplicate the three byte-identical target WASM binaries via hardlinks so
// tar stores the WASM payload once while every target directory still extracts
// a self-contained regular file on Linux, macOS, and Windows NTFS.
let hardlinkDeduplicated = true;
const canonicalWasm = targetWasmPaths.web;
for (const target of ["nodejs", "bundler"]) {
  const targetWasm = targetWasmPaths[target];
  const tempLink = `${targetWasm}.hardlink-tmp`;
  rmSync(tempLink, { force: true });
  try {
    linkSync(canonicalWasm, tempLink);
    renameSync(tempLink, targetWasm);
  } catch (error) {
    rmSync(tempLink, { force: true });
    if (["EPERM", "EXDEV", "ENOTSUP", "ENOSYS"].includes(error?.code)) {
      hardlinkDeduplicated = false;
      console.warn(
        `warning: could not hardlink ${target} WASM (${error.code}); archive will contain duplicate WASM copies`,
      );
      break;
    }
    throw error;
  }
}

mkdirSync(outputRoot, { recursive: true });

async function createTarGzLevel9(baseDir, entryName, destination) {
  const tarProc = spawn("tar", ["-cf", "-", "-C", baseDir, entryName], {
    cwd: repoRoot,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exitPromise = new Promise((resolveExit, rejectExit) => {
    tarProc.once("error", rejectExit);
    tarProc.once("exit", (code, signal) => {
      if (code === 0) resolveExit();
      else rejectExit(new Error(`tar exited with code=${code} signal=${signal}`));
    });
  });
  try {
    await Promise.all([
      pipeline(
        tarProc.stdout,
        createGzip({ level: 9 }),
        createWriteStream(destination),
      ),
      exitPromise,
    ]);
  } catch (error) {
    rmSync(destination, { force: true });
    throw error;
  }
}

await createTarGzLevel9(outputRoot, artifactName, archivePath);

const archiveBytes = statSync(archivePath).size;
const archiveMaxBytes = pinnedInt("ARCHIVE_MAX_BYTES");
const wasmRawBytes = targetManifest.web.bytes;
const wasmGzipBytes = targetManifest.web.gzip_bytes;
const wasmMaxRawBytes = pinnedInt("WASM_MAX_RAW_BYTES");
const wasmMaxGzipBytes = pinnedInt("WASM_MAX_GZIP_BYTES");

const formatMiB = (n) => `${(n / (1024 * 1024)).toFixed(2)} MiB`;
console.log(
  `created ${archivePath} (${archiveBytes} bytes / ${formatMiB(archiveBytes)}, budget ${archiveMaxBytes} bytes; ` +
    `wasm raw=${wasmRawBytes} B, gzip9=${wasmGzipBytes} B, hardlink_dedup=${hardlinkDeduplicated})`,
);

if (process.env.GITHUB_STEP_SUMMARY) {
  const summary = [
    "### Standalone Artifact Size",
    "",
    "| Metric | Actual | Budget |",
    "| --- | ---: | ---: |",
    `| WASM raw | ${wasmRawBytes.toLocaleString("en-US")} B (${formatMiB(wasmRawBytes)}) | ${wasmMaxRawBytes.toLocaleString("en-US")} B (${formatMiB(wasmMaxRawBytes)}) |`,
    `| WASM gzip-9 | ${wasmGzipBytes.toLocaleString("en-US")} B (${formatMiB(wasmGzipBytes)}) | ${wasmMaxGzipBytes.toLocaleString("en-US")} B (${formatMiB(wasmMaxGzipBytes)}) |`,
    `| Archive (\`.tar.gz\`) | ${archiveBytes.toLocaleString("en-US")} B (${formatMiB(archiveBytes)}) | ${archiveMaxBytes.toLocaleString("en-US")} B (${formatMiB(archiveMaxBytes)}) |`,
    "",
  ].join("\n");
  writeFileSync(process.env.GITHUB_STEP_SUMMARY, summary, { flag: "a" });
}

if (wasmRawBytes > wasmMaxRawBytes) {
  throw new Error(
    `WASM raw size ${wasmRawBytes} bytes exceeds budget ${wasmMaxRawBytes} bytes`,
  );
}
if (wasmGzipBytes > wasmMaxGzipBytes) {
  throw new Error(
    `WASM gzip-9 size ${wasmGzipBytes} bytes exceeds budget ${wasmMaxGzipBytes} bytes`,
  );
}
if (archiveBytes > archiveMaxBytes) {
  throw new Error(
    `standalone archive size ${archiveBytes} bytes exceeds budget ${archiveMaxBytes} bytes (hardlink_dedup=${hardlinkDeduplicated})`,
  );
}

function copyTree(source, destination) {
  mkdirSync(destination, { recursive: true });
  for (const entry of readdirSync(source, { withFileTypes: true })) {
    const from = join(source, entry.name);
    const to = join(destination, entry.name);
    if (entry.isDirectory()) copyTree(from, to);
    else copyFileSync(from, to);
  }
}
