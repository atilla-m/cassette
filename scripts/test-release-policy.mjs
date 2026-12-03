import assert from "node:assert/strict";
import test from "node:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { validateReleaseArguments } from "./release-policy.mjs";
import { parseTauriInvocation, validateTauriInvocation } from "./tauri.mjs";
import { generateUpdateFeed, snapshotUpdatePair } from "./generate-update-feed.mjs";
const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
const pkg = JSON.parse(read("package.json"));
const config = JSON.parse(read("src-tauri/tauri.conf.json"));
const overlay = JSON.parse(read("src-tauri/tauri.updater.conf.json"));
const expectedVersion = "0.1.0-beta.15";
const expectedBeta = expectedVersion.split("-", 2)[1];
const assertCargoLockVersion = (path, packageName, version = expectedVersion) => {
  const contents = read(path);
  const pattern = new RegExp(`name = "${packageName}"\\r?\\nversion = "${version.replaceAll(".", "\\.")}"`);
  assert.match(contents, pattern);
  assert.match(contents.replace(/\r?\n/g, "\r\n"), pattern);
};

test("active release version sources remain synchronized", () => {
  const packageLock = JSON.parse(read("package-lock.json"));
  assert.match(pkg.version, /^\d+\.\d+\.\d+-beta\.[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*$/);
  assert.equal(packageLock.version, pkg.version);
  assert.equal(packageLock.packages[""].version, pkg.version);
  assert.equal(config.version, pkg.version);
  assert.equal(/^version\s*=\s*"([^"]+)"/m.exec(read("src-tauri/Cargo.toml"))?.[1], pkg.version);
  assertCargoLockVersion("src-tauri/Cargo.lock", "cassette", pkg.version);
  assert.match(read("scripts/update-verifier/Cargo.toml"), new RegExp(`^version = "${expectedVersion.replaceAll(".", "\\.")}"$`, "m"));
  assertCargoLockVersion("scripts/update-verifier/Cargo.lock", "cassette-update-verifier");

  assert.match(read("src/routes/+page.svelte"), /const appVersion = packageInfo\.version/);
  assert.match(read(`docs/RELEASE-NOTES-${expectedVersion}.md`), new RegExp(expectedVersion.replaceAll(".", "\\.")));
  assert.match(read(`docs/RELEASING-${expectedBeta}.md`), /Windows and Linux release checklist/i);
  const readme = read("README.md");
  assert.ok(readme.includes(`/releases/tag/v${expectedVersion}`));
  assert.ok(readme.includes(`/releases/tag/windows-v${expectedVersion}`));
  for (const currentDownload of [
    "Cassette_0.1.0-beta.15_amd64.AppImage",
    "Cassette_0.1.0-beta.15_amd64.deb",
    "Cassette-0.1.0-beta.15-1.x86_64.rpm",
    "Cassette_0.1.0-beta.15_x64-setup.exe",
  ]) {
    assert.ok(readme.includes(currentDownload), `published beta.15 download is advertised: ${currentDownload}`);
  }
  for (const historicalDownload of [
    "Cassette_0.1.0-beta.4_amd64.AppImage",
    "Cassette_0.1.0-beta.4_amd64.deb",
    "Cassette-0.1.0-beta.4-1.x86_64.rpm",
  ]) {
    assert.ok(readme.includes(historicalDownload), `published beta.4 download remains available: ${historicalDownload}`);
  }

  for (const path of [
    "scripts/build-release.mjs",
    "scripts/generate-update-feed.mjs",
    "scripts/audit-release-artifacts.py",
    "scripts/test-signature-safety.py",
    ".github/workflows/ci.yml",
    ".github/workflows/release.yml",
    ".github/workflows/publish-update-feed.yml",
  ]) {
    assert.ok(read(path).includes(expectedVersion), `${path} must select ${expectedVersion}`);
  }
});

test("AppImage filesystem exclusion is limited to the host Wayland client", () => {
  const patterns = read("src-tauri/.appimageignore")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith("#"));
  assert.deepEqual(patterns, [
    "usr/lib/libwayland-client.so*",
    "usr/lib/*/libwayland-client.so*",
    "usr/lib64/libwayland-client.so*",
    "lib/libwayland-client.so*",
    "lib64/libwayland-client.so*",
  ]);
  assert.equal(config.bundle.linux.appimage.bundleMediaFramework, true);
  assert.equal(config.bundle.resources["../LICENSE"], "LICENSE");
});

test("default and credential-free Linux packaging cannot produce AppImage", () => {
  assert.ok(!config.bundle.targets.includes("appimage"));
  assert.equal(pkg.scripts["release:linux"], "node scripts/build-release.mjs --bundles deb,rpm");
  assert.equal(validateReleaseArguments(["--bundles", "deb,rpm"], config, overlay, {}, "linux"), false);
  for (const args of [["--bundles", "appimage"], ["--bundles", "all"], ["--bundles", "deb,rpm", "--config", "arbitrary"]]) {
    assert.throws(() => validateReleaseArguments(args, config, overlay, {}, "linux"));
  }
});

test("signed path stops without production configuration before invoking builder", () => {
  const args = pkg.scripts["release:linux:signed"].split(" ").slice(2);
  assert.throws(() => validateReleaseArguments(args, { plugins: {} }, overlay, {}, "linux"), /public verification key/);
  assert.throws(() => validateReleaseArguments(args, config, overlay, { TAURI_CONFIG: "override" }, "linux"), /TAURI_CONFIG/);
});

test("Windows signing requires the exact NSIS command and a signing key", () => {
  const args = pkg.scripts["release:windows:signed"].split(" ").slice(2);
  assert.throws(() => validateReleaseArguments(args, config, overlay, {}, "win32"), /signing credentials/);
  const fixture = { TAURI_SIGNING_PRIVATE_KEY: "fixture" };
  assert.equal(validateReleaseArguments(args, config, overlay, fixture, "win32"), true);
  assert.throws(() => validateReleaseArguments(args, config, overlay, fixture, "linux"));
  assert.throws(() => validateReleaseArguments([...args, "--config", "arbitrary"], config, overlay, fixture, "win32"));
});

test("npm tauri wrapper finds build and bundle after every supported global verbosity form", () => {
  for (const args of [
    ["-v", "build"],
    ["--verbose", "build"],
    ["-vv", "bundle"],
    ["-v", "--verbose", "build"],
  ]) {
    const parsed = parseTauriInvocation(args);
    assert.equal(parsed.command, args.at(-1));
    assert.equal(parsed.commandIndex, args.length - 1);
  }
});

test("npm tauri root parser rejects hidden, value-taking, separator, and reordered commands", () => {
  for (const args of [
    ["--config", "hidden.json", "build"],
    ["--target", "x86_64-unknown-linux-gnu", "build"],
    ["--", "build", "--bundles", "appimage"],
    ["--help", "build"],
    ["unknown", "build"],
  ]) {
    assert.throws(() => parseTauriInvocation(args), /unsupported|ambiguous|standalone/i);
  }
  assert.throws(
    () => validateTauriInvocation(["build", "--verbose", "bundle"]),
    /ambiguous/i,
  );
});

test("ordinary build and bundle reject every AppImage, all, config, feature, and separator bypass", () => {
  const attempts = [
    ["build", "--bundles", "appimage"],
    ["-v", "build", "--bundles", "appimage"],
    ["--verbose", "bundle", "--bundles", "all"],
    ["build", "--bundles=appimage"],
    ["bundle", "--bundles=all"],
    ["build", "-bappimage"],
    ["build", "-b=appimage"],
    ["build", "--bundles", "deb", "appimage"],
    ["build", "--config", "arbitrary"],
    ["bundle", "--config=arbitrary"],
    ["build", "-carbitrary"],
    ["build", "--features", "signed-updater"],
    ["bundle", "--features=signed-updater"],
    ["bundle", "-f=signed-updater"],
    ["build", "--features", "diagnostic", "signed-updater"],
    ["build", "--", "--bundles", "appimage"],
    ["-v", "bundle", "--debug", "--config", "arbitrary", "--bundles=appimage"],
  ];
  for (const args of attempts) {
    assert.throws(() => validateTauriInvocation(args), /AppImage|all-bundle|config|signed-updater|separator/i);
  }
  assert.throws(
    () => validateTauriInvocation(["build"], { TAURI_CONFIG: "override.json" }),
    /config-overlay/i,
  );
});

test("normal development, information, and ordinary build invocations remain permitted", () => {
  for (const args of [
    [],
    ["--help"],
    ["--version"],
    ["dev"],
    ["-v", "dev", "--host", "127.0.0.1"],
    ["info"],
    ["signer", "generate", "--help"],
    ["build"],
    ["--verbose", "build", "--debug"],
    ["bundle", "--bundles", "deb,rpm"],
  ]) {
    assert.doesNotThrow(() => validateTauriInvocation(args, {}));
  }
});

test("native-only installation and recoverable initialization remain mandatory", () => {
  const permissions = JSON.parse(read("src-tauri/capabilities/linux-updater.json")).permissions;
  assert.ok(permissions.every((permission) => !permission.startsWith("updater:")));
  const frontend = read("src/lib/api/updates.ts");
  assert.ok(!frontend.includes("@tauri-apps/plugin-updater"));
  assert.match(frontend, /invoke\("install_cassette_update"/);
  assert.match(frontend, /operationId: update\.operationId/);
  const page = read("src/routes/+page.svelte");
  assert.match(page, /const confirmedUpdate = availableUpdate/);
  assert.match(page, /installCassetteUpdate\(confirmedUpdate/);
  const native = read("src-tauri/src/updates.rs");
  assert.match(native, /application startup continues/);
  assert.match(native, /valid_configuration/);
  assert.match(native, /platform::bundle_type\(\)/);
  assert.match(native, /BundleType::AppImage/);
  assert.match(native, /pending_authorizes/);
  assert.match(native, /still_matches_path/);
  assert.match(native, /operation_id/);
});

function assertReleaseWorkflowPolicy(ci, release, feed, generator) {
  const signedLinuxJob = release.match(/\r?\n  build-linux:\r?\n([\s\S]*?)\r?\n  draft-release:/)?.[1];
  assert.ok(!ci.includes(".AppImage"));
  assert.ok(signedLinuxJob);
  assert.match(signedLinuxJob, /runs-on: ubuntu-24\.04/);
  assert.match(signedLinuxJob, /dpkg --compare-versions "\$webkit_version" ge "2\.52"/);
  assert.match(signedLinuxJob, /GSTREAMER_PLUGINS_DIR: \$\{\{ runner\.temp \}\}\/cassette-gstreamer-plugins/);
  assert.match(signedLinuxJob, /test ! -e "\$plugins_target\/libgstneonhttpsrc\.so"/);
  assert.match(signedLinuxJob, /test "\$\(git rev-parse HEAD\)" = "\$GITHUB_SHA"/);
  assert.ok(release.includes(`- "v${expectedVersion}"`));
  assert.ok(release.includes(`docs/RELEASING-${expectedBeta}.md`));
  assert.match(release, /test "\$GITHUB_REF_NAME" = "v\$project_version"/);
  assert.ok(!/v0\.1\.0-beta\.1(?!\d)/.test(release));
  assert.ok(!release.includes("v0.1.0-beta.2"));
  assert.ok(!release.includes('"v0.1.0-beta.4"'));
  for (const path of [
    "release-assets/linux/deb/Cassette_0.1.0-beta.15_amd64.deb",
    "release-assets/linux/rpm/Cassette-0.1.0-beta.15-1.x86_64.rpm",
    "release-assets/linux/appimage/Cassette_0.1.0-beta.15_amd64.AppImage",
    "release-assets/linux/appimage/Cassette_0.1.0-beta.15_amd64.AppImage.sig",
  ]) {
    assert.match(release, new RegExp(path.replaceAll(".", "\\.")));
  }
  assert.match(release, /npm run release:linux:signed/);
  assert.match(release, /node scripts\/verify-update.mjs/);
  assert.match(release, /needs: \[preflight, build-linux\]/);
  assert.match(release, /-F draft=true/);
  assert.match(release, /-F prerelease=true/);
  assert.match(release, /gh api --paginate --slurp "repos\/\$\{GH_REPO\}\/releases\?per_page=100"/);
  assert.match(release, /test "\$release_count" -eq 1/);
  assert.match(release, /test "\$release_count" -le 1/);
  assert.match(release, /release_id="\$\(jq -r '\.id' <<<"\$created_release"\)"/);
  assert.match(release, /git\/ref\/tags\/\$\{tag\}/);
  assert.match(release, /commits\/\$\{tag\}/);
  assert.doesNotMatch(release, /--clobber/);
  assert.match(release, /gh api "repos\/\$\{GH_REPO\}\/releases\/\$\{release_id\}"/);
  assert.match(release, /test "\$\(jq -r '\.published_at == null'/);
  assert.ok(!release.includes("releases/tags/${tag}"));
  assert.ok(!release.includes("release:windows"));
  assert.match(feed, /types: \[published\]/);
  assert.match(feed, /github.event.release.prerelease == true/);
  assert.ok(feed.includes(`github.event.release.tag_name == 'v${expectedVersion}'`));
  assert.ok(feed.includes('git rev-parse "refs/tags/${RELEASE_TAG}^{commit}"'));
  assert.ok(!/v0\.1\.0-beta\.1(?!\d)/.test(feed));
  assert.ok(!feed.includes("v0.1.0-beta.2"));
  assert.ok(feed.includes(`Cassette_${expectedVersion}_amd64.AppImage.sig`));
  assert.match(feed, /APPIMAGE_FILE:/);
  assert.ok(generator.includes(`version !== "${expectedVersion}"`));
  assert.match(generator, /verifyUpdate\(snapshot.image, snapshot.signature/);
  assert.match(generator, /readFileSync\(snapshot.signature/);
  assert.ok(!feed.includes("contents: write"));
}

test("feed generation rejects prior releases and mismatched beta.15 tags before reading assets", () => {
  const base = {
    RELEASE_PUBLISHED_AT: "2026-09-15T00:00:00Z",
    RELEASE_NOTES_FILE: "unused-notes",
    APPIMAGE_SIGNATURE_FILE: "unused-signature",
    APPIMAGE_FILE: "unused-image",
    OUTPUT_DIR: "unused-output",
  };
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.1", RELEASE_TAG: "v0.1.0-beta.1" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.2", RELEASE_TAG: "v0.1.0-beta.2" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.4", RELEASE_TAG: "v0.1.0-beta.4" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.5.1", RELEASE_TAG: "v0.1.0-beta.5.1" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.6", RELEASE_TAG: "v0.1.0-beta.6" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.7", RELEASE_TAG: "v0.1.0-beta.7" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.8", RELEASE_TAG: "v0.1.0-beta.8" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.10", RELEASE_TAG: "v0.1.0-beta.10" }),
    /Release tag\/version mismatch/,
  );
  assert.throws(
    () => generateUpdateFeed({ ...base, RELEASE_VERSION: "0.1.0-beta.15", RELEASE_TAG: "v0.1.0-beta.2" }),
    /Release tag\/version mismatch/,
  );
});

test("release/feed require exact signed assets and verification; CI has no AppImage", () => {
  assertReleaseWorkflowPolicy(
    read(".github/workflows/ci.yml"),
    read(".github/workflows/release.yml"),
    read(".github/workflows/publish-update-feed.yml"),
    read("scripts/generate-update-feed.mjs"),
  );
});

for (const [name, ending] of [["LF", "\n"], ["CRLF", "\r\n"]]) {
  test(`release/feed policy accepts ${name} and rejects a downgraded AppImage runner`, () => {
    const withEnding = (text) => text.replace(/\r?\n/g, ending);
    const ci = withEnding(read(".github/workflows/ci.yml"));
    const release = withEnding(read(".github/workflows/release.yml"));
    const feed = withEnding(read(".github/workflows/publish-update-feed.yml"));
    const generator = withEnding(read("scripts/generate-update-feed.mjs"));
    assert.doesNotThrow(() => assertReleaseWorkflowPolicy(ci, release, feed, generator));

    const downgraded = release.replace("runs-on: ubuntu-24.04", "runs-on: ubuntu-22.04");
    assert.notEqual(downgraded, release);
    assert.throws(
      () => assertReleaseWorkflowPolicy(ci, downgraded, feed, generator),
      (error) => error.code === "ERR_ASSERTION"
        && error.expected instanceof RegExp
        && error.expected.source === "runs-on: ubuntu-24\\.04",
    );

    const unpaginated = release.replace("gh api --paginate --slurp", "gh api --slurp");
    assert.notEqual(unpaginated, release);
    assert.throws(
      () => assertReleaseWorkflowPolicy(ci, unpaginated, feed, generator),
      (error) => error.code === "ERR_ASSERTION"
        && error.expected instanceof RegExp
        && error.expected.source.includes("--paginate"),
    );
  });
}

function draftReleaseScript(release) {
  const lines = release.split(/\r?\n/);
  const step = lines.findIndex((line) => line.trim() === "- name: Create draft prerelease and upload exact Linux assets");
  assert.notEqual(step, -1);
  const run = lines.findIndex((line, index) => index > step && line.trim() === "run: |");
  assert.notEqual(run, -1);
  const nextStep = lines.findIndex((line, index) => index > run && line.startsWith("      - name:"));
  return lines.slice(run + 1, nextStep === -1 ? undefined : nextStep)
    .map((line) => line.replace(/^ {10}/, ""))
    .join("\n");
}

const mockGh = String.raw`
MOCK_ASSETS_UPLOADED=0
jq() {
  # Windows jq.exe writes CRLF; model the Linux release runner's LF output.
  command jq "$@" | tr -d '\r'
}
gh() {
  printf '%s\n' "$*" >> "$MOCK_LOG"
  case "$1 $2" in
    "api --paginate")
      if [[ "$MOCK_SCENARIO" == duplicate || ( "$MOCK_SCENARIO" == late_duplicate && "$(< "$MOCK_LOG")" == *"api -X POST"* ) ]]; then
        printf '[[{"id":123,"tag_name":"v0.1.0-beta.15"},{"id":124,"tag_name":"v0.1.0-beta.15"}]]\n'
      elif [[ "$MOCK_SCENARIO" == existing ]]; then
        printf '[[{"id":123,"tag_name":"v0.1.0-beta.15"}]]\n'
      else
        # A newly created draft remains invisible to both list requests.
        printf '[[]]\n'
      fi
      ;;
    "api -X")
      [[ "$3" == POST && "$4" == "repos/$GH_REPO/releases" ]]
      [[ " $* " == *" -f tag_name=$GITHUB_REF_NAME "* && " $* " == *" -f target_commitish=$GITHUB_SHA "* ]]
      [[ " $* " == *" -F draft=true "* && " $* " == *" -F prerelease=true "* ]]
      printf '{"id":123,"tag_name":"v0.1.0-beta.15"}\n'
      ;;
    "api repos/$GH_REPO/git/ref/tags/$GITHUB_REF_NAME")
      printf 'refs/tags/v0.1.0-beta.15\n'
      ;;
    "api repos/$GH_REPO/commits/$GITHUB_REF_NAME")
      if [[ "$MOCK_SCENARIO" == wrong_target ]]; then
        printf '0000000000000000000000000000000000000000\n'
      else
        printf '%s\n' "$GITHUB_SHA"
      fi
      ;;
    "api repos/$GH_REPO/releases/123")
      if [[ "$MOCK_SCENARIO" == existing_asset ]]; then
        assets='[{"name":"Cassette_0.1.0-beta.15_amd64.deb"}]'
      elif [[ "$MOCK_ASSETS_UPLOADED" == 1 ]]; then
        assets='[{"name":"Cassette_0.1.0-beta.15_amd64.deb"},{"name":"Cassette-0.1.0-beta.15-1.x86_64.rpm"},{"name":"Cassette_0.1.0-beta.15_amd64.AppImage"},{"name":"Cassette_0.1.0-beta.15_amd64.AppImage.sig"}]'
      else
        assets='[]'
      fi
      if [[ "$MOCK_SCENARIO" == not_draft ]]; then
        draft=false
      else
        draft=true
      fi
      printf '{"id":123,"tag_name":"v0.1.0-beta.15","draft":%s,"prerelease":true,"published_at":null,"assets":%s}\n' "$draft" "$assets"
      ;;
    "release upload")
      [[ " $* " != *" --clobber "* ]]
      MOCK_ASSETS_UPLOADED=1
      ;;
    *) printf 'Unexpected gh call: %s\n' "$*" >&2; return 1 ;;
  esac
}
`;
const testBash = process.env.CASSETTE_TEST_BASH || (process.platform === "win32"
  ? join(process.env.ProgramFiles ?? "C:\\Program Files", "Git", "bin", "bash.exe")
  : "bash");

for (const [name, ending] of [["LF", "\n"], ["CRLF", "\r\n"]]) {
  test(`draft creation uses returned ID even while ${name} release lists remain stale`, () => {
    const directory = mkdtempSync(join(tmpdir(), "cassette-draft-race-test-"));
    const log = join(directory, "gh-calls");
    writeFileSync(log, "");
    const script = draftReleaseScript(read(".github/workflows/release.yml").replace(/\r?\n/g, ending));
    const environment = {
      ...process.env,
      GH_REPO: "atilla-m/cassette",
      GH_TOKEN: "mock-only",
      GITHUB_REF_NAME: "v0.1.0-beta.15",
      GITHUB_SHA: "0123456789abcdef0123456789abcdef01234567",
      RELEASE_VERSION: "0.1.0-beta.15",
      // The spawned Git Bash already runs in directory, so use a relative path.
      MOCK_LOG: "gh-calls",
    };
    try {
      for (const [scenario, expectedExit, expectedPost, expectedUpload] of [
        ["delayed", 0, true, true],
        ["existing", 0, false, true],
        ["duplicate", 1, false, false],
        ["late_duplicate", 1, true, false],
        ["existing_asset", 1, true, false],
        ["not_draft", 1, true, false],
        ["wrong_target", 1, false, false],
      ]) {
        writeFileSync(log, "");
        const result = spawnSync(testBash, ["-x", "-c", `${mockGh}\n${script}`], {
          cwd: directory,
          encoding: "utf8",
          env: { ...environment, MOCK_SCENARIO: scenario },
        });
        const calls = readFileSync(log, "utf8");
        assert.equal(result.status, expectedExit,
          `${name} ${scenario}: ${result.error?.message ?? ""} ${result.stderr}; calls: ${calls}`);
        assert.equal(calls.includes("api -X POST"), expectedPost, `${name} ${scenario}: create`);
        assert.equal(calls.includes("release upload"), expectedUpload, `${name} ${scenario}: upload`);
        assert.ok(!calls.includes("--clobber"), `${name} ${scenario}: no overwrite`);
        if (expectedUpload) {
          const upload = calls.split("\n").find((line) => line.startsWith("release upload "));
          assert.deepEqual(upload.split(" ").slice(3), [
            "release-assets/linux/deb/Cassette_0.1.0-beta.15_amd64.deb",
            "release-assets/linux/rpm/Cassette-0.1.0-beta.15-1.x86_64.rpm",
            "release-assets/linux/appimage/Cassette_0.1.0-beta.15_amd64.AppImage",
            "release-assets/linux/appimage/Cassette_0.1.0-beta.15_amd64.AppImage.sig",
          ]);
        }
        if (scenario === "delayed") {
          assert.match(calls, /api repos\/atilla-m\/cassette\/releases\/123/);
          assert.equal(calls.match(/api --paginate/g)?.length, 2);
        }
      }
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
}

test("feed snapshot cannot publish a signature changed after verification", () => {
  const directory = mkdtempSync(join(tmpdir(), "cassette-feed-snapshot-test-"));
  const image = join(directory, "Cassette_0.1.0-beta.15_amd64.AppImage");
  const signature = `${image}.sig`;
  writeFileSync(image, "original AppImage bytes");
  writeFileSync(signature, "signature bytes accepted by the verifier");
  const snapshot = snapshotUpdatePair(image, signature, "0.1.0-beta.15");
  try {
    const cryptographicallyVerifiedBytes = readFileSync(snapshot.signature, "utf8");
    writeFileSync(signature, "signature bytes swapped after verification");
    writeFileSync(image, "AppImage bytes swapped after verification");
    const bytesSerializedIntoFeed = readFileSync(snapshot.signature, "utf8");
    assert.equal(bytesSerializedIntoFeed, cryptographicallyVerifiedBytes);
    assert.notEqual(bytesSerializedIntoFeed, readFileSync(signature, "utf8"));
    assert.equal(readFileSync(snapshot.image, "utf8"), "original AppImage bytes");
  } finally {
    snapshot.dispose();
    rmSync(directory, { recursive: true, force: true });
  }
});
