# Installed private Wi-Fi trial

Keep the trial on HOLD until current review, the staged signatures, administrator custody of the Mac installation, and both installed devices are independently verified. Run it on a logged-in arm64 Mac with the installed services and one owner-controlled physical iPhone on the same private Wi-Fi. Opening and closing a phone View leaves the Mac Runtime in its existing tmux session.

## Release prerequisites

- Confirm the landed Phase 3 integration commit is an ancestor of both the live integration base and the exact Phase 4 candidate head. The Phase 3 baseline includes the original installed-service proof and installed acceptance tooling. Retain the actual passing W3 installed report, its independently retained digest, and the matching build record for the tested revision and tree. The tracked W3 report can be a HOLD record. Use the installed acceptance procedure to obtain the real PASS. [Phase 3 integration](https://github.com/serhii-nochevnyi/remote-sessions/pull/190) · [Service proof](https://github.com/serhii-nochevnyi/remote-sessions/pull/184) · [Acceptance tooling](https://github.com/serhii-nochevnyi/remote-sessions/pull/189) · [Installed Mac workflow](LOCAL-DESKTOP-WORKFLOW.md)
- Use full Xcode, the iPhoneOS SDK, the Rust arm64 iOS target, an authorized Apple signing team, its Mac signing identity, and a development provisioning profile for the selected arm64 iPhone. Confirm that `xcode-select -p` points to the approved Xcode installation, that the phone is paired to Xcode with Developer Mode, and that you recorded its model and iOS version/build. Use the release Mac's device help to confirm each devicectl flag and result field. [Apple device tooling](https://developer.apple.com/documentation/xcode/interacting-with-devices-using-the-command-line)
- Use the authorized release account with read access to authenticated Shipyard architecture and code review records. Its canonical installation lives under `~/.codex/shipyard`. Obtain `W4_VERIFIER_INSTALL_SHA256` from the release authority's independently retained record of the approved `~/.codex/agents/.shipyard-manifest.json` bytes for this installation. The local manifest and matching verifier files alone cannot establish provenance. Provision the verifier from that pinned installation and retain it under administrator custody in the release kit. Use administrator-managed, signed standalone arm64-capable node and gh in `/usr/local/bin` with system library dependencies only. Authenticate gh to the canonical GitHub repository through its normal account configuration. The source build uses Node 24, the checked-in npm lock and the pinned Rust toolchain.
- Use one active iPhone build-number allocator for this bundle across all release environments. The `1000.*` build namespace is reserved for the trial. Each reservation consumes a build number, including when staging later fails.
- Review the locked `snow` 0.10.3 baseline and its transitive dependencies for the exact candidate. Advisory RUSTSEC-2026-0626 rules out the originally drafted 0.10.0 candidate.

~~~sh
xcodebuild -version
xcrun --sdk iphoneos --show-sdk-path
rustup target list --installed
xcrun devicectl list devices
xcrun devicectl device info apps --help
xcrun devicectl device info processes --help
xcrun devicectl device process launch --help
~~~

Check out the live Phase 4 integration PR's exact head in the canonical epic worktree. The worktree must be clean and use the canonical origin and graph. The review binds the repository, PR number, exact head and base names and OIDs, Git tree OID, and the digest of the Git archive. Obtain the canonical conform architecture verdict and complete passing independent code/security review for the exact tuple.

The release authority designates the independent reviewer by GitHub numeric user ID. That reviewer approves the exact open PR head in GitHub with a JSON review body. Substitute the actual values and use a UTC ISO 8601 expiry. Obtain the artifact path from current code-review evidence and hash that sealed artifact. The reviewer attests to each listed area. The external release authority and the installed helper verify the canonical verdicts and the reviewer's current, non-dismissed approval. The approval must cover the full host guard lifetime at each check.

~~~json
{
  "schema": "remote-sessions.w4-independent-review.v1",
  "expires_at": "<UTC ISO 8601 expiry>",
  "review": {
    "repository": "serhii-nochevnyi/remote-sessions",
    "pr": 123,
    "head_ref": "feat/direct-wi-fi-session-trial",
    "head": "<head OID>",
    "base_ref": "main",
    "base": "<base OID>",
    "tree": "<tree OID>",
    "archive_sha256": "<digest of git archive --format=tar HEAD>",
    "artifact_ref": "<canonical sealed artifact path>",
    "artifact_sha256": "<sealed artifact digest>"
  },
  "covers": [
    "snow_pin_and_transitive_lock",
    "upstream_vectors_and_bounded_framing",
    "apple_keychain_storage",
    "first_and_lost_pin_approval",
    "typed_lease_input",
    "default_denial"
  ]
}
~~~

### Provision the release kit

Have the release authority approve and supply a separate copy of the staging entry point, its Python dependency and the Swift verifier source for the administrator to install. Vouch for that copy independently of the PR being staged. Use a protected release checkout or separately retained, reviewed kit supplied by the release authority. The release kit owns the staging entry point, authority binary and all tools that produce the authorization. The independently supplied verifier installation digest pins the scripts and references used by those tools.

From the approved release kit source, compile and install the authority binary on the arm64 Mac. `W4_AUTHORIZED_KIT_SOURCE` names the approved source root. Set `W4_RELEASE_PYTHON` to the release-authorized absolute Python 3.12 or later executable outside the candidate checkout. Install into a clean `/Library/RemoteSessionsW4ReleaseKit` from private provisioning scratch. Run the Python snapshot step as the release account so it reads the intended verifier installation. Before copying the native binaries, inspect `/bin/ls -ldeOn / /usr /usr/local /usr/local/bin /usr/local/bin/node /usr/local/bin/gh` using the custody criteria below.

~~~sh
W4_RELEASE_KIT=/Library/RemoteSessionsW4ReleaseKit
W4_KIT_BUILD=$(mktemp -d "${TMPDIR%/}/w4-kit-build.XXXXXXXX")
/usr/bin/xcrun swiftc -parse-as-library -O -target arm64-apple-macos13.0 \
  -D W4_RELEASE_AUTHORITY -module-cache-path "$W4_KIT_BUILD/swift-cache" \
  "$W4_AUTHORIZED_KIT_SOURCE/scripts/w4_review_helper.swift" -o "$W4_KIT_BUILD/w4-release-authority"
sudo /usr/bin/install -d -o root -g wheel -m 0755 "$W4_RELEASE_KIT" "$W4_RELEASE_KIT/scripts"
sudo /usr/bin/install -o root -g wheel -m 0555 "$W4_KIT_BUILD/w4-release-authority" "$W4_RELEASE_KIT/"
sudo /usr/bin/install -o root -g wheel -m 0444 \
  "$W4_AUTHORIZED_KIT_SOURCE/scripts/w4_wifi_trial.py" \
  "$W4_AUTHORIZED_KIT_SOURCE/scripts/build_installed_mac.py" "$W4_RELEASE_KIT/scripts/"

"$W4_RELEASE_PYTHON" -I -S - "$W4_RELEASE_KIT" "$W4_KIT_BUILD" "$W4_VERIFIER_INSTALL_SHA256" <<'PY'
from pathlib import Path
import sys

kit, scratch, pin = sys.argv[1:]
sys.path.append(str(Path(kit) / "scripts"))
from w4_wifi_trial import home_directory, stage_verifier_bundle

stage_verifier_bundle(home_directory() / ".codex", Path(scratch) / "W4Verifier", pin)
PY

sudo /bin/cp -R "$W4_KIT_BUILD/W4Verifier" "$W4_RELEASE_KIT/W4Verifier"
sudo /usr/sbin/chown -R root:wheel "$W4_RELEASE_KIT/W4Verifier"
sudo /bin/chmod -R a+rX,go-w "$W4_RELEASE_KIT/W4Verifier"
sudo /usr/bin/install -d -o root -g wheel -m 0755 "$W4_RELEASE_KIT/W4Verifier/bin"
sudo /usr/bin/install -o root -g wheel -m 0555 \
  /usr/local/bin/node /usr/local/bin/gh "$W4_RELEASE_KIT/W4Verifier/bin/"
sudo /bin/chmod -RN "$W4_RELEASE_KIT"
~~~

## Stage and install

Use private directories outside the source checkout. Keep private tool output, the release record and report there. Do not retain terminal contents, keystroke traces, provisioning profiles, private keys or credentials in the report.

### Retain the iPhone build-number ledger

The original allocator is the release account with the authoritative ledger at `~/Library/Application Support/Remote Sessions W4 Release/iphone-build-numbers`. Before the bundle's first trial allocation, the release authority provisions that account's private directory with mode `0700` and an empty ledger with mode `0600`. Keep both owned by the account. If the bundle already has reservations, use its existing ledger, including reservations from failed stages.

The release authority keeps the current ledger digest separately from the ledger and the candidate artifacts. Before staging, obtain that digest from the authority's retained record and set `W4_EXPECTED_BUILD_NUMBER_LEDGER_SHA256`. The stager checks the ledger against the digest with the allocation lock held. A missing, rolled-back or mismatched ledger yields HOLD.

As soon as a reservation succeeds, record `W4_RESERVED_IPHONE_BUILD_NUMBER` and `W4_IPHONE_BUILD_NUMBER_LEDGER_SHA256` from the staging output in the authority's record. Use that digest for the next stage even if this stage subsequently fails. If output is lost or staging is interrupted during reservation, pause staging until the authority reconciles the original ledger with the last retained reservation. Preserve every consumed number.

When an installation environment needs a new IPA, stage on the original allocator with development provisioning for the selected phone if that environment can produce the required review bindings. If staging must move, wait for any active staging run to finish and stop allocation on the original account. Transfer the complete current ledger byte for byte to the replacement release account's ledger path. Keep the directory private and set the receiving account's ownership and the same modes. Obtain the expected digest independently from the release authority's current record. Before enabling allocation on the replacement account, archive the original ledger privately outside its active path so only the receiving account can allocate. Use the retained digest with `--expected-build-number-ledger-sha256` for the first stage on the replacement account. The next reservation continues after every number consumed on the original account. If the current ledger or its independently retained digest is unavailable or mismatched, keep fresh staging on HOLD.

### Stage the signed candidate

Have an administrator provision a dedicated staging parent at `/Library/RemoteSessionsW4Staging` and a release-account-owned private `0700` staging directory directly beneath it. Every ancestor from `/` through that parent must be a real administrator-owned directory (owner UID `0`), with no group or other write bits and no extended ACL. The parent must remain under administrator custody throughout compilation and signing. A private directory under the release account's home or a temporary directory does not satisfy this ancestry contract. Run these provisioning commands from the release account using `sudo` so the final directory gets that account's ownership.

~~~sh
W4_STAGE_PARENT=/Library/RemoteSessionsW4Staging
sudo /usr/bin/install -d -o root -g wheel -m 0755 "$W4_STAGE_PARENT"
sudo /bin/chmod -N "$W4_STAGE_PARENT"
sudo /usr/bin/install -d -o "$(id -u)" -g "$(id -g)" -m 0700 "$W4_STAGE_PARENT/release"
W4_STAGE="$W4_STAGE_PARENT/release"
~~~

Use the canonical absolute path for `W4_STAGE`, without symlinks or `..` components. The stager checks every ancestor with the same administrator ownership, mode, real-directory and ACL rules as the release kit, then checks the release account's ownership and `0700` mode on the staging directory. It rejects untrusted ancestry before reserving an iPhone build number or invoking any compiler or signer. Keep this dedicated directory for one active staging run at a time.

~~~sh
umask 077
W4_EVIDENCE=$(mktemp -d "${TMPDIR%/}/w4-evidence.XXXXXXXX")
/bin/ls -ldeOn / /Library "$W4_RELEASE_KIT" "$W4_RELEASE_KIT/scripts" \
  "$W4_RELEASE_KIT/scripts/w4_wifi_trial.py" "$W4_RELEASE_KIT/scripts/build_installed_mac.py" \
  "$W4_RELEASE_KIT/w4-release-authority" "$W4_STAGE_PARENT" "$W4_STAGE" /usr /usr/local /usr/local/bin \
  /usr/local/bin/node /usr/local/bin/gh > "$W4_EVIDENCE/staging-tool-custody.txt" 2>&1
/bin/ls -lReOn "$W4_RELEASE_KIT/W4Verifier" >> "$W4_EVIDENCE/staging-tool-custody.txt" 2>&1
~~~

Before launching the stager, inspect the saved listing. Each ancestor directory and tool entry must have owner UID `0`, no group or other write bit, and no extended ACL. The staging directory itself must be owned by the release account with mode `0700`. The path components must be real directories. The scripts and executables must be regular files with one hard link. A symlink or an unreadable entry is HOLD. Keep the checkout and its Git metadata under the release account's control. The stager checks the kit's verifier tree against the pinned file digests and verifies the signatures and arm64 system-only library dependencies of the installed `node` and `gh` copies. It checks that Node is version 24.

Set `W4_RELEASE_WORKTREE` to the absolute path of the clean candidate checkout. Use absolute paths for the retained W3 report and build record. Run the stager from outside the candidate checkout as the unprivileged release account.

~~~sh
(
  cd "$W4_STAGE" || exit
  "$W4_RELEASE_PYTHON" -I -S "$W4_RELEASE_KIT/scripts/w4_wifi_trial.py" --stage \
    --release-worktree "$W4_RELEASE_WORKTREE" --staging-dir "$W4_STAGE" --team "$APPLE_TEAM" \
    --reviewer-id "$APPROVED_REVIEWER_ID" --mac-signing-identity "$MAC_SIGNING_IDENTITY" \
    --w3-evidence "$W3_REPORT" --w3-evidence-sha256 "$W3_REPORT_SHA256" \
    --w3-build-record "$W3_BUILD_RECORD" \
    --expected-verifier-install-sha256 "$W4_VERIFIER_INSTALL_SHA256" \
    --expected-build-number-ledger-sha256 "$W4_EXPECTED_BUILD_NUMBER_LEDGER_SHA256"
)
~~~

Before extracting the archive or compiling and running candidate preflight, the stager invokes the administrator-installed verifier. The verifier checks the custody and identity of its own installation and tool tree, then authenticates the live open PR, base and head refs and commits, tree, archive digest, sealed review path and digest, and exact independent GitHub approval. It passes the resulting authorization directly to the release stager over the subprocess output pipe. Candidate preflight gets a private copy of the verifier tools and must agree with the sealed review in the authorization. Every external recheck runs the tools in the administrator-owned kit.

The stager verifies the authorized archive digest before extracting into private scratch. Candidate preflight, the Swift signer and helper, and both platform builds consume that extraction. The Swift settings and Mac host review stamp carry the same reviewed archive digest. Use a staging volume that supports macOS immutable file flags. The stager protects the retained scratch directory, archive, source and verified preflight tools with those flags and checks their filesystem identities before and after the commands that consume them. Together with the administrator-owned ancestry, the protected scratch directory preserves source pathname custody while the compiler runs. It repeats source and live authorization checks before signing and publication. Keep the staging directory under release account custody, its ancestors under administrator custody, and the approved toolchain and signing setup under release account custody throughout staging.

The stager seals both npm workspace dependency directories immediately after the locked installation, then builds and seals the shared frontend assets. It verifies those inputs through Mac bundling and iPhone generation, compilation, signing and publication. The Mac build also seals its generated resource map and staged resources. For iPhone staging, the stager derives the Tauri configuration with the reserved build number and authorized development team, then generates and seals the Xcode project. It compiles the arm64 Rust library with the Cargo lockfile and prepares a separate signing project with that library and the reviewed iPhone plist settings. A macOS sandbox denies Xcode writes to the input tree during archiving and export and denies the export command writes to the verified Xcode archive and export options. Cargo outputs, Xcode derived data, the archive and the exported IPA use sibling scratch paths. The original archive is retained byte for byte. Generated inputs and build outputs stay out of version control.

A changed, missing or unexpected build input, or a failure to apply or verify its protection, results in HOLD. A moved ref, a changed review or approval, a missing or malformed authorization, or an approval too close to expiry also results in HOLD.

Set `CANDIDATE` and `CANDIDATE_MANIFEST_SHA256` from the successful staging output. Independently retain the manifest digest. Keep the staged Mac artifact, signed iPhone IPA, and private `release-record.json` before installation. The release record includes `live_review_authorization` with the reviewed tuple, reviewer ID, approval ID, approval body SHA-256 and UTC expiry in Unix seconds. Its `source_custody` field records digests for the reviewed source archive, derived Tauri configuration, installed dependencies, frontend assets, Mac bundle inputs, generated iOS project, signing project, Xcode archive and export options. The stager checks the retained archive, Mac ZIP and signed iPhone IPA digests before publishing the candidate. Each stage obtains fresh authorization from the protected verifier. The signed Mac helper checks installed identity and refreshes the live review during operation.

### Verify the received candidate and destination review context

Transfer the complete candidate directory into private custody on a volume that supports macOS immutable file flags. Use a release-account-owned directory with mode `0700` outside the source checkout and keep its parent path under private custody. The manifest, binding, source archive, Mac ZIP and iPhone IPA must be release-account-owned regular files with one link each and no group or other write bits. Obtain `CANDIDATE_MANIFEST_SHA256` separately from the release authority's independently retained staging output. Run this check from the destination Mac's intended release login, without `sudo`, using its administrator-installed release kit. Set `W4_RELEASE_WORKTREE` to the destination's canonical review checkout and `CANDIDATE` to the received directory. For a separate destination, create a private `W4_EVIDENCE` directory there for the source checks and installed observations.

~~~sh
"$W4_RELEASE_PYTHON" -I -S "$W4_RELEASE_KIT/scripts/w4_wifi_trial.py" --verify-handoff \
  --candidate-manifest "$CANDIDATE/candidate.json" \
  --expected-candidate-manifest-sha256 "$CANDIDATE_MANIFEST_SHA256" \
  --release-worktree "$W4_RELEASE_WORKTREE" || exit $?
~~~

The check seals the directory and the five files with the user immutable flag (`uchg`). It authenticates the sealed manifest bytes before reading any artifact hash or bundle version, then checks `source.tar`, `mac.zip`, `phone.ipa` and the candidate binding against that manifest. It verifies the directory and file identities before and after the live authorization. A missing or mismatched manifest digest, a missing or changed artifact, failed protection, or a failed review-context check yields HOLD and exits 2. On HOLD, stop before extracting an archive, running candidate commands or installing either app. Use the authority's independently retained manifest digest.

The candidate binds the absolute review checkout and graph paths, the verifier installation digest and tool digests, the exact sealed review path and digest, and the independent reviewer. The destination must resolve those checkout and graph paths and have access to the matching review records, verifier installation and GitHub authentication from its own login. The protected verifier checks that context and the live approval with the same review checks used at installed startup and refresh. Offer installation-only handoff only after this check passes and the IPA's development provisioning covers the selected phone. Keep the ledger with the active allocator.

If the destination needs different bindings, keep this candidate on HOLD. Have the release authority approve and provision the required verifier installation and canonical review context. Obtain a current independent approval for the exact review tuple, including the sealed artifact path and digest in that context. Follow [Retain the iPhone build-number ledger](#retain-the-iphone-build-number-ledger) and stage a fresh signed candidate with those bindings and provisioning for the selected phone. Verify the new candidate from the destination login with its own independently retained manifest digest.

After PASS, set `CANDIDATE` to the canonical path printed as `W4_VERIFIED_CANDIDATE` and set `W4_SOURCE_ARCHIVE_SHA256` and `W4_IPHONE_BUNDLE_VERSION` from the same output. Match the verified phone version against the retained release record's `iphone_build_number_reservation.bundle_version`. Use the source archive, Mac ZIP and iPhone IPA from that directory for extraction and installation. The seals remain in place after PASS. Keep the directory path under private custody and leave its seals intact while using the candidate. When retiring the candidate, the release account can clear the flags with `chflags nouchg` on the directory and the five sealed files.

~~~sh
W4_SOURCE_CHECKOUT=$(mktemp -d "${TMPDIR%/}/w4-source.XXXXXXXX")
tar -xf "$CANDIDATE/source.tar" -C "$W4_SOURCE_CHECKOUT"
npm --prefix "$W4_SOURCE_CHECKOUT" ci
make -C "$W4_SOURCE_CHECKOUT" check
make -C "$W4_SOURCE_CHECKOUT" check-native
if test -f "$W4_SOURCE_CHECKOUT/docs/P0-RUNTIME-EVIDENCE.json"; then
  mv "$W4_SOURCE_CHECKOUT/docs/P0-RUNTIME-EVIDENCE.json" "$W4_EVIDENCE/historical-P0.json"
fi
CARGO_TARGET_DIR="$W4_SOURCE_CHECKOUT/target" make -C "$W4_SOURCE_CHECKOUT" check-runtime
~~~

Require every source check to succeed. After `make check-runtime` exits zero, retain the newly generated `docs/P0-RUNTIME-EVIDENCE.json` byte for byte as `source-lifecycle.json` in the private evidence directory. Use a fresh destination and mode `0600`. Keep any archived historical report under its separate name.

~~~sh
(
  umask 077
  set -C
  cat "$W4_SOURCE_CHECKOUT/docs/P0-RUNTIME-EVIDENCE.json" > "$W4_EVIDENCE/source-lifecycle.json" &&
    shasum -a 256 "$W4_EVIDENCE/source-lifecycle.json"
)
~~~

Set `W4_SOURCE_LIFECYCLE_SHA256` to the digest just printed. At collection, compute the binding digest from the verified archive digest and the fresh report digest, both in lowercase hex.

~~~sh
printf 'remote-sessions.w4-source-lifecycle.v1\n%s\n%s\n' \
  "$W4_SOURCE_ARCHIVE_SHA256" "$W4_SOURCE_LIFECYCLE_SHA256" | shasum -a 256
~~~

Record the printed binding digest in the release account's separate retained record, outside the evidence directory and assembled report. Use that recorded value for `W4_SOURCE_LIFECYCLE_BINDING_SHA256` at grading. If the original report or its independent binding record is unavailable, obtain a fresh lifecycle result from the verified archive.

### Verify administrator custody before launch

Have an administrator unpack `"$CANDIDATE/mac.zip"` with `ditto -x -k` in private administrator-controlled scratch and install the exact app at `/Applications/Remote Sessions.app`. Start with a clear destination so the copy cannot merge with an older bundle. The reviewed builder sets directories and executables to `0755` and data files to `0644` in the packaged app. Preserve those modes and the staged bytes, set owner UID `0` throughout the installed copy, clear group and other write bits, and remove extended ACLs from the installed copy. A release-account-owned installation is HOLD, even if it is signed and the helper has mode `0555`.

`/` and `/Applications` must be real, root-owned directories with no extended ACLs. `/` must also have no group or other write bit. If `/Applications` is group- or other-writable, the administrator must protect the installed bundle directory itself with `sudo /usr/bin/chflags schg '/Applications/Remote Sessions.app'`. Verify that the bundle listing shows the system immutable flag `schg`. A listing with only the user immutable flag `uchg` is HOLD in a writable `/Applications`.

Save the custody listing from the release account before opening the app or starting the helper. Look for directory (`d`) and regular-file (`-`) types in the first column, numeric owner `0`, no group or other `w` except for the `/Applications` case above, and link count `1` for every regular file. Check both the `+` ACL marker and the ACL entries that `ls -e` prints below a path. Inspect those lines even when the mode ends in `@` for extended attributes. An ACL on a checked path, a symbolic link, an unexpected type, or a failed inspection is HOLD. Apply these checks to every directory and file in the retained `W4Verifier` tree, including `bin/node`, `bin/gh`, the scripts and their packaged dependencies.

~~~sh
MAC_APP='/Applications/Remote Sessions.app'
(
  /bin/ls -ldeOn / /Applications "$MAC_APP" "$MAC_APP/Contents" \
    "$MAC_APP/Contents/Info.plist" "$MAC_APP/Contents/MacOS" \
    "$MAC_APP/Contents/Helpers" "$MAC_APP/Contents/Helpers/w4-review-helper" \
    "$MAC_APP/Contents/Resources" "$MAC_APP/Contents/Resources/host-agent" &&
  MAC_EXECUTABLE=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$MAC_APP/Contents/Info.plist") &&
  /bin/ls -ldeOn "$MAC_APP/Contents/MacOS/$MAC_EXECUTABLE" &&
  /usr/bin/find -P "$MAC_APP/Contents/Resources/W4Verifier" -exec /bin/ls -ldeOn {} +
) > "$W4_EVIDENCE/installed-mac-custody.txt" 2>&1
~~~

Keep the listener disabled on HOLD. If custody fails during a guard refresh, disable the listener and stop phone input. The launcher checks installed custody before executing the signed helper. Before activating or refreshing the guard, the helper confirms installed custody, checks custody throughout the retained tool tree, and verifies its sealed digests. If an inspection fails or tooling reports HOLD, retain the exact diagnostic and exit status, the custody listings with the affected paths, the independently retained candidate manifest digest when available, and any failed Mac capture JSON in private evidence storage. Have the administrator correct the installation and repeat the checks before starting a fresh run.

### Verify signatures

Unpack `"$CANDIDATE/phone.ipa"` with `ditto -x -k` in private scratch and select its sole signed Payload app. Set `PHONE_APP` to that path and `DEVICE` to the selected Xcode device identifier. Keep the extracted app in private custody through installation.

~~~sh
codesign --verify --deep --strict "$MAC_APP"
codesign --verify --strict "$MAC_APP/Contents/Resources/host-agent"
codesign --verify --strict "$MAC_APP/Contents/Helpers/w4-review-helper"
codesign --verify --strict "$PHONE_APP"
codesign --display --verbose=4 --arch arm64 "$MAC_APP/Contents/Helpers/w4-review-helper"
codesign --display --verbose=4 --arch arm64 "$PHONE_APP"
/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$PHONE_APP/Info.plist"
/usr/libexec/PlistBuddy -c 'Print :NSLocalNetworkUsageDescription' "$PHONE_APP/Info.plist"
~~~

Compare the helper identifier, team and arm64 CDHash to the authenticated manifest. Verify the following exact requirement with codesign --verify --strict and -R against the installed helper, substituting the team and hash. Require the unpacked phone app's `CFBundleVersion` to equal the verified `W4_IPHONE_BUNDLE_VERSION` before installing it. A mismatch yields HOLD. The phone purpose must read **Connect to your Mac over Wi-Fi to view and control your existing Remote Sessions.**

~~~text
anchor apple generic and identifier "dev.remotesessions.w4-review-helper" and certificate leaf[subject.OU] = "<TEAM>" and cdhash H"<CDHash>"
~~~

### Check access from the release account and launch

After custody and signature checks pass, run this preflight in the logged-in release account without `sudo`. Use the same hash-verified Mac ZIP to identify every packaged path and its intended executable mode, including any additional retained programs. The preflight checks the helper's executable access without running it. Only the retained Node and GitHub CLI binaries run, using their local version commands.

~~~sh
W4_ACCESS_STATUS=0
(
  python3 - "$MAC_APP" "$CANDIDATE/mac.zip" <<'PY' || exit $?
import os
from pathlib import Path, PurePosixPath
import stat
import sys
from zipfile import BadZipFile, ZipFile

app = Path(sys.argv[1])
if os.geteuid() == 0 or not app.is_absolute():
    sys.exit("HOLD: use the unprivileged release account and an absolute installed app path")

def check(path, kind, access, description):
    if not kind(path.lstat().st_mode) or not os.access(path, access):
        sys.exit(f"HOLD: {description} required at {path}")

try:
    for path in reversed((app, *app.parents)):
        check(path, stat.S_ISDIR, os.X_OK, "directory traversal")
    for name in ("Helpers/w4-review-helper", "Resources/host-agent",
                 "Resources/W4Verifier/bin/node", "Resources/W4Verifier/bin/gh"):
        check(app / "Contents" / name, stat.S_ISREG, os.R_OK | os.X_OK, "read and execute access")
    with ZipFile(sys.argv[2]) as archive:
        archive.getinfo(f"{app.name}/")
        for entry in archive.infolist():
            parts = PurePosixPath(entry.filename).parts
            if not parts or parts[0] != app.name or parts[-1].startswith("._"):
                continue  # ditto may store AppleDouble metadata alongside payload entries.
            if ".." in parts:
                sys.exit(f"HOLD: invalid staged path {entry.filename}")
            path = app.joinpath(*parts[1:])
            mode = entry.external_attr >> 16
            if stat.S_ISDIR(mode):
                check(path, stat.S_ISDIR, os.R_OK | os.X_OK, "directory listing and traversal")
            elif stat.S_ISREG(mode) and mode & 0o111:
                check(path, stat.S_ISREG, os.R_OK | os.X_OK, "read and execute access")
            elif stat.S_ISREG(mode):
                check(path, stat.S_ISREG, os.R_OK, "read access")
            else:
                sys.exit(f"HOLD: unexpected staged entry type at {path}")
except (OSError, BadZipFile, KeyError) as error:
    sys.exit(f"HOLD: {error}")
PY
  W4_TOOLS="$MAC_APP/Contents/Resources/W4Verifier/bin"
  /usr/bin/env -i PATH=/usr/bin:/bin HOME="$HOME" "$W4_TOOLS/node" --version &&
  /usr/bin/env -i PATH=/usr/bin:/bin HOME="$HOME" "$W4_TOOLS/gh" --version &&
  echo 'PASS: installed Mac access from the release account'
) > "$W4_EVIDENCE/installed-mac-access.txt" 2>&1 || W4_ACCESS_STATUS=$?
printf 'exit status: %s\n' "$W4_ACCESS_STATUS" >> "$W4_EVIDENCE/installed-mac-access.txt"
~~~

Retain the access log with the custody and signature evidence. An inaccessible or missing entry or a failed version command is HOLD. Keep the listener disabled and have the administrator correct the installation, then repeat custody, signature and release-account access checks.

After the Mac checks pass, open the app from Finder and complete normal service Setup in the logged-in release account. Use a disposable release account without a pre-existing service registration for a different build. Setup reuses an existing registration, so replacing the bundle alone can leave an older agent running. Sample and match the actual live agent before continuing. The W3 PASS report comes from the earlier installed baseline run.

~~~sh
xcrun devicectl device install app --device "$DEVICE" "$PHONE_APP"
~~~

## Observe the installed service and signed guard

Use the administrator-installed release kit collector and the original retained manifest digest. Each Mac capture writes a fresh `mac-<stage>.json` in the same private evidence directory. Keep the listener off and the signed helper stopped for `before_restart`. The collector runs the same-UID guard denial probe during that capture.

~~~sh
w4() {
  "$W4_RELEASE_PYTHON" -I -S "$W4_RELEASE_KIT/scripts/w4_wifi_trial.py" "$@" \
    --candidate-manifest "$CANDIDATE/candidate.json" \
    --mac-candidate "$CANDIDATE/mac.zip" \
    --expected-candidate-manifest-sha256 "$CANDIDATE_MANIFEST_SHA256"
}
capture_mac() {
  local capture_stage="$1"
  shift
  w4 --capture-mac "$capture_stage" --installed-mac "$MAC_APP" \
    --observation-output "$W4_EVIDENCE/mac-$capture_stage.json" "$@"
}
capture_attachment() {
  w4 --capture-attachment "$1" \
    --expected-phone-receipt-sha256 "$2" \
    --observation-output "$W4_EVIDENCE/attachment-$1.json"
}
capture_mac before_restart
~~~

Collect the Mac stages in this order. The Guard column shows which guard must be active at each capture. Repeated guard names require the same helper process and guard channel.

| Capture | Guard |
| --- | --- |
| `before_restart` | none |
| `helper_enabled` | probe guard |
| `helper_terminated` | none |
| `keychain_denied` | Claude guard |
| `claude_before` | Claude guard |
| `claude_enabled` | Claude guard |
| `after_restart` | none |
| `claude_resumed` | resumed Claude guard |
| `claude_disabled` | resumed Claude guard |
| `codex_before` | Codex guard |
| `codex_enabled` | Codex guard |
| `codex_disabled` | Codex guard |

The collector resolves the actual launchd job and PID, reads the kernel's CS_OPS_CDHASH, samples process start with proc_pidinfo and resolves the executable with proc_pidpath. It verifies the installed bundle and the actual service executable against the staged arm64 identity, including both copies of the packaged agent bytes, then rechecks the PID, start, live CDHash and path after the bind sample. Use the PID from `before_restart` as `AGENT_PID` for the diagnostic commands before the restart. [XNU code-signing operations](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/codesign.h) · [Apple code signature hashes](https://developer.apple.com/documentation/technotes/tn3126-inside-code-signing-hashes)

~~~sh
launchctl print "gui/$(id -u)/dev.remotesessions.app.host-agent"
lsof -nP -a -p "$AGENT_PID" -iTCP -sTCP:LISTEN
~~~

During `before_restart`, the release-account collector sends only the typed guard opener over private IPC. It checks the peer PID and requires the exact `Review helper denied` error without a challenge. The redacted `guard_denial` outcome is retained inside `mac-before_restart.json`. Wait for that capture to succeed before starting the probe helper.

For each helper start, use the installed launcher below in a separate Terminal session as the logged-in release account without `sudo`. Define `w4` there with the same candidate, retained manifest digest and installed app path. Wait for both activation and refresh messages before continuing.

~~~sh
w4 --start-installed --installed-mac "$MAC_APP"
~~~

Start the probe helper with the listener off. After it reports activation and refresh, explicitly select the private Wi-Fi address on Mac and enable the listener. Run `capture_mac helper_enabled` and confirm only the selected IPv4 address and displayed port are listening. The collector reads the signed helper's native first-refresh acknowledgment for the sampled host and retains the redacted `guard_refresh` outcome inside `mac-helper_enabled.json`. After the capture succeeds, leave Wi-Fi enabled and end the probe helper with Ctrl-C. Wait for the helper to exit and for the listener to close on its own, then run `capture_mac helper_terminated`. Confirm that guard access ceased and the existing Mac View remained usable. Record the signed helper identity and these outcomes.

Start a new signed helper for the Keychain-denial check after capturing `helper_terminated`. Use the same installed launcher for that start at step 1 below. Any review failure, unexpected channel loss or guard expiry closes admission and requires a fresh review check and explicit owner enable.

## Independently observe the signed iPhone app

Use the CoreDevice UUID shown by `xcrun devicectl list devices` as `DEVICE` for the same paired physical iPhone throughout the trial. Run the collector in each of the following windows, in order. The collector runs the installed-app inventory, app launch and running-process commands directly. It records their wall-clock and monotonic invocation intervals, checks their results against the selected device and staged app, and binds the receipt to the preceding Mac capture and the current boot. The following Mac capture authenticates that receipt and issues its own live running-process query on the same device to confirm the launch PID and installed executable path before sampling the Mac listener.

| Phone stage | After Mac capture | Before Mac capture |
| --- | --- | --- |
| `claude` | `keychain_denied` | `claude_before` |
| `after_relaunch` | `after_restart` | `claude_resumed` |
| `codex` | `codex_before` | `codex_enabled` |

After each successful stage, record the receipt SHA-256 printed by the collector in a private run log held separately under the release authority's custody. Associate each digest with this trial and its stage. Take `W4_PHONE_CLAUDE_SHA256`, `W4_PHONE_RELAUNCH_SHA256`, and `W4_PHONE_CODEX_SHA256` from that independent log. Supply the current stage's digest for the following Mac capture and any attachment, the preceding stage's digest for the next phone collection, and the final Codex digest for grading. A missing independent record yields HOLD.

~~~sh
umask 077
W4_EVIDENCE=$(cd "$W4_EVIDENCE" && pwd -P)
capture_phone() {
  w4 --capture-phone "$PHONE_STAGE" \
    --device "$DEVICE" --phone-candidate "$CANDIDATE/phone.ipa" \
    --observation-output "$W4_EVIDENCE/phone-$PHONE_STAGE.json" "$@"
}
~~~

When the fresh inventory supplies both `teamIdentifier` and `cdHash` for `architecture` set to `arm64`, the collector verifies the signature from those fields. Otherwise `capture_phone` resolves the selected CoreDevice UUID to its hardware UDID and starts CLI LLDB from the approved Xcode installation. Keep the paired iPhone connected and available for debugging under its approved development provisioning. The collector selects that device in LLDB and attaches to the launched PID. Run the capture from the release account with the app free of other debugger attachments. [Apple device tooling](https://developer.apple.com/documentation/xcode/interacting-with-devices-using-the-command-line) · [LLDB process memory API](https://lldb.llvm.org/python_api/lldb.SBProcess.html)

LLDB checks the stopped PID and the path from `NSBundle.mainBundle.executableURL`, then reads only that file through an NSData buffer. It writes the bytes and, after successful detachment, the receipt through private file descriptors inherited from the collector. The receipt binds the byte digest to the capture ID, stage, device, PID, executable path and launch digest. The collector retains both outputs, verifies the arm64 signature against the staged IPA and takes the running-process sample.

Matching signed bytes and a manually prepared receipt still yield HOLD without the live debugger outputs. Repeat earlier manual LLDB captures using the updated collector. A failed attach, short transfer or failed detach yields HOLD. Identical signed executable bytes across stages are valid with separate live exports and fresh device observations. Both signature branches match the launch and running paths to the main executable named in the signed manifest. Each stage must match the staged bundle ID, build, team and 20-byte arm64 CDHash before the next Runtime operation.

Use the original release-account-owned directory with mode `0700` for all three stages. Keep each collector receipt `phone-<stage>.json` and the exact `phone-<stage>-apps.json`, `phone-<stage>-launch.json` and `phone-<stage>-processes.json` at their original paths with mode `0600`. Keep the separate `mac-<stage>-phone-processes.json` query output for each following Mac capture, with the same permissions. Also retain `phone-<stage>-lldb.json` and `phone-<stage>-lldb.arm64` for each LLDB export, along with the signed IPA. These files contain device identifiers, executable paths, Xcode diagnostics and, for the LLDB branch, executable bytes. Keep them and the independent digest log out of source control and published evidence. Use the redacted report for publication. The administrator-installed collector, release account, selected Xcode tools and separately held digest log form the custody boundary. Retain the digests at collection time and use those original pins when grading. Missing, linked, altered, reused or crossed observations and failed signature or relaunch checks yield HOLD. Preserve failed observations privately and follow [Cleanup and retry](#cleanup-and-retry).

## Perform both owner journeys

After each successful provider listener enable, read the current IPv4 address and port in the Mac's **Private Wi-Fi** panel and enter that endpoint on the foreground iPhone. The port can change when enabling Wi-Fi again, including after the agent restarts. For an ordinary pinned connection, use **Connect**, or use **Reconnect to the same Runtime** when the current phone app launch remembers that target.

For each phone View, open **View identifiers** (`Ідентифікатори перегляду`) below the terminal after observing its redraw. Run the corresponding `capture_attachment` command with the View still open and the verified iPhone app in the foreground. At the prompts, transcribe the Session, Runtime, View and attachment epoch from that live View, then enter the endpoint used for the connection. Enter IDs as 32 lowercase hexadecimal characters, omitting UUID hyphens where applicable.

Keep the verified iPhone paired with the collector Mac over USB and both devices on automatic date and time during those captures. Keep the session connected to the selected private Wi-Fi endpoint. The collector looks up that iPhone's hardware UDID from its verified CoreDevice UUID, collects the phone's filtered native log through `/usr/bin/log collect --device-udid`, and checks the phone process again before writing the receipt. It matches the Mac trust event to the live native View by the authenticated connection ID and matches the phone event by that ID and all four attachment identifiers. If log collection, process matching, or clock checks fail, the stage is HOLD.

The collector checks the four transcribed identifiers against the installed agent's native View event and checks the target against the managed Runtime inventory. It rechecks the signed iPhone launch on either side of the connection samples. The event must come from the installed agent in the same Mac boot after the signed launch and listener capture. Its socket descriptor, peer port and opaque socket generation must all match the single established connection to that listener. After collecting both trust events, the collector checks that the same native View is still live. Closing or replacing it during collection yields HOLD, including when the TCP connection stays open. Keep the listener and View open until collection finishes. Keep the original receipts in the same private directory as the Mac and iPhone captures.

1. **Keychain denial before trust.** With the listener off after `helper_terminated`, use the installed launcher once to start the Claude helper. With its guard active, lock the login Keychain to force a cold read and attempt to enable Wi-Fi once. Confirm the enable fails. Attempt to connect from the signed iPhone and verify that it cannot connect or obtain Session/Runtime metadata, Views or grants. With the Keychain still locked and the same agent and guard running, collect the denial.

   ~~~sh
   capture_mac keychain_denied
   ~~~

   Verify that no listener is bound. The failed enable must emit the installed agent's native `AccessDenied` event with `catalog=no_approved_phone` before `capture_mac keychain_denied` begins. During the capture, the collector queries the local macOS unified log for that earlier event after the initial listener and owner status samples and before their rechecks. Both owner status samples must also confirm no approved phone. The collector writes `keychain-denial.json` beside `mac-keychain_denied.json` after those checks pass. Record the printed receipt SHA-256 at collection. After a successful capture, restore normal login Keychain access while leaving the helper running. Keep that same helper and guard through `keychain_denied`, `claude_before`, and `claude_enabled`.

2. **Claude Code.** Use a disposable Runtime already created on Mac. Set `PHONE_STAGE=claude`, run `capture_phone`, and retain the printed digest. With the listener still off after Keychain recovery, run `capture_mac claude_before --expected-phone-receipt-sha256 "$W4_PHONE_CLAUDE_SHA256"`. Explicitly enable the selected private Wi-Fi address, run `capture_mac claude_enabled`, and make a fresh connection from the foreground iPhone to the displayed endpoint. Record local-network permission, reachability and no inventory before approval. Compare both live fingerprints. Confirm on iPhone, then use Mac's exact pending connection approval. Open a read-only View of that existing Runtime, observe redraw, and run `capture_attachment claude_initial "$W4_PHONE_CLAUDE_SHA256"`. Deliberately acquire control. On an empty disposable line type one x without Enter and observe it once as delivery evidence.
3. **Disconnect and reconnect.** Confirm the Mac View and managed tmux Runtime survive. Edit the unsent line locally without submitting. Reconnect from iPhone to the same Session and Runtime on the original listener. Verify a fresh View and epoch, redraw, no second Runtime, no replay, and control still unclaimed. Run `capture_attachment claude_reconnected "$W4_PHONE_CLAUDE_SHA256"` before restarting the Mac agent.
4. **Restart and recover the same trust.** Keep both native Keychain states and the Mac's approved phone record intact. The `claude_initial` receipt anchors the original approval, and `claude_reconnected` captures the existing approval and Keychain pin match before restart. Keep the Claude listener enabled until the installed agent restarts. Leave the Claude helper running when you issue the restart.

   ~~~sh
   launchctl kickstart -k "gui/$(id -u)/dev.remotesessions.app.host-agent"
   ~~~

   After the agent restarts, wait for the old helper to exit. If it is still running, end it with Ctrl-C before the capture. Capture `after_restart` with the listener off and no active guard, then start the replacement Claude helper. Before using the installed launcher for that start, confirm the capture shows a new PID and process start for the same staged agent and verify that the existing tmux Runtime survived. Keep that replacement guard through `claude_resumed` and `claude_disabled`.

   Fully terminate the iPhone app. Set `PHONE_STAGE=after_relaunch` and run `capture_phone --expected-phone-receipt-sha256 "$W4_PHONE_CLAUDE_SHA256"` to relaunch it. Confirm the foreground app on the phone and retain the printed digest. Explicitly enable Wi-Fi and run `capture_mac claude_resumed --expected-phone-receipt-sha256 "$W4_PHONE_RELAUNCH_SHA256"` before connecting. Enter the newly displayed endpoint on iPhone. Use **Connect** and open the existing Claude Code Runtime from the inventory. If a pairing prompt or new approval appears, stop and retain the trial as HOLD. While the relaunched phone's View is open and control is unclaimed, run `capture_attachment claude_resumed "$W4_PHONE_RELAUNCH_SHA256"`. The Session and Runtime must match the original. The connection, View and epoch must each differ from both earlier attachments. The collector must find the original approved phone ID and the original host pin digest with existing-trust decisions on both sides. Disable Wi-Fi and run `capture_mac claude_disabled` with the replacement helper still running.

5. **Codex.** Use the second disposable Mac-created Runtime. After `claude_disabled`, stop the resumed Claude helper and start a distinct Codex helper and guard before `codex_before`. Wait for the stopped helper to exit, then use the installed launcher for the Codex helper. With the listener still off, run `capture_mac codex_before`. Set `PHONE_STAGE=codex`, run `capture_phone --expected-phone-receipt-sha256 "$W4_PHONE_RELAUNCH_SHA256"`, and retain the printed digest. The collector runs fresh commands even when the same iPhone process continues from `after_relaunch`. Keep the Codex guard through `codex_enabled` and `codex_disabled`.

   Explicitly enable Wi-Fi, run `capture_mac codex_enabled --expected-phone-receipt-sha256 "$W4_PHONE_CODEX_SHA256"`, and enter the newly displayed endpoint on iPhone. If iPhone is still connected, deliberately disconnect it. With the phone disconnected, tap **Re-pair** (`Створити пару заново`) for the same Mac. This clears the iPhone's host pin and retains its own Keychain identity. Compare the new live fingerprint on both devices, confirm it on iPhone, and approve that exact pending connection on Mac. Verify that inventory remains closed until approval.

   Open the existing managed Codex Runtime on iPhone. With the read-only View still open, run `capture_attachment codex_initial "$W4_PHONE_CODEX_SHA256"`. The collector requires fresh approval and native evidence that the iPhone needed the Mac pin. Complete the deliberate-control, non-submitting marker and disconnect observations. Reconnect using the existing approval and pin, open the same Codex Session and Runtime, and confirm the redraw with control unclaimed. While that View is live, run `capture_attachment codex_reconnected "$W4_PHONE_CODEX_SHA256"`. Keep the same Codex listener and guard active through both receipts. Reconnect must create a distinct connection, accepted TCP socket generation, View and epoch.

Hold on a missing prerequisite, unsigned or changed artifact, stale review, unexpected address, permission failure, fingerprint mismatch, unclear Keychain denial or recovery, restart evidence mismatch, or uncertain input. Stop the listener and discontinue phone input while investigating.

## Cleanup and retry

At the end of Codex, disable Wi-Fi and leave the Codex helper and guard active. If the Disable reply is lost, retry Disable while that guard is still active. The retry preserves the original listener closure and advances the owner revision to fence delayed Enable requests. With the listener off, use the Mac's **Private Wi-Fi** panel to revoke access for the exact paired trial iPhone approved during the Codex run. Wait for the revoke to succeed and verify that the panel no longer lists a paired phone. Run `capture_mac codex_disabled` while the same guard remains active and the listener stays closed. A lost Disable reply is recoverable when the native revocation event and both owner status samples still carry the exact closure. A lost closure witness, a replacement guard, or an intervening listener bind yields HOLD, including a bind to the same address and port.

The final capture requires both original Codex attachment receipts. The collector checks both accepted sockets from those receipts against both final Mac TCP samples and requires both peers to be absent before printing a digest. A peer still present in either sample, a contradictory socket identity, or a missing receipt or socket identity yields HOLD. Keep failed observations in the private capture directory.

Record the SHA-256 printed by the successful final capture in the release account's separate retained record, outside the capture directory and assembled report. Use that recorded value for `W4_FINAL_MAC_CAPTURE_SHA256` when grading. End the helper, wait for it to exit and confirm that normal Mac-local use and both tmux Runtimes continue after revocation. Record the observed results for the final report. Keep Wi-Fi disabled and the trial on HOLD if cleanup, revocation or either live Codex witness is uncertain. `codex_disabled` is the last collector stage.

| Choice | When to use it | What to do |
| --- | --- | --- |
| Regrade the original retained evidence | The source lifecycle result, original capture chains, independent digests and signed artifacts are intact, including after final revocation. | Use the original private files and the separately recorded lifecycle binding, final Mac capture and Codex iPhone receipt digests. Preserve attachment receipt modification times. Correct the assembled observations or report from retained records and rerun the full validator. Keep the listener off. |
| Recapture before cleanup | The required live stage is still current, all prior captures are valid, and the original process, guard, launch, listener and trust conditions for this stage still hold. The required output paths must be fresh. | Collect the missing observation in sequence before moving to the next stage or ending the active helper. Keep all earlier and failed evidence. If a capture would overwrite an existing file or the required transition has already passed, keep the run on HOLD and use a fresh trial. |
| Start a fresh trusted trial | New live evidence is needed after final revocation, or the original capture sequence cannot be completed. | Retain the previous run privately, finish safe cleanup of any pairing from that run, and use the provisioning and approval steps below. Repeat the run from the first capture in a fresh private evidence directory. |

Durable revocation causes that Mac catalog to reject the revoked iPhone's Keychain identity, including after an agent restart. **Re-pair** clears only the iPhone's saved Mac pin. It leaves the phone identity and the Mac's revocation record intact.

For a fresh trusted trial, provision one of these environments before starting the capture sequence.

- Use a replacement owner-controlled arm64 physical iPhone whose native phone identity has never been approved or revoked in this Mac's catalog. Confirm Xcode pairing, Developer Mode and development provisioning for that device, and install the matching signed candidate.
- To reuse the same physical iPhone, use a separately provisioned disposable Mac release environment with its own login Keychain, catalog and installed service registration. Complete normal installed Setup there with fresh state. Leave the old environment's catalog and revocation intact. At the initial Claude connection, use **Re-pair** from the disconnected foreground iPhone to clear the old Mac pin and start a fresh handshake with the new Mac endpoint.

For either option, recheck the release prerequisites, current review, exact signed artifacts, Mac custody and live installed service before starting. If the existing signed IPA's development provisioning does not cover the selected iPhone or a fresh approved candidate is otherwise required, follow [Retain the iPhone build-number ledger](#retain-the-iphone-build-number-ledger) for staging and handoff. Install the matching Mac and iPhone artifacts from the resulting candidate. Start with no active paired phone on Mac. Use one physical iPhone for all three phone captures. Carry out the Keychain-denial check before establishing trust. At the initial Claude connection, use the current displayed private IPv4 address and port and verify that inventory stays closed before approval. Compare both live fingerprints, confirm the match on iPhone, and approve only that exact pending connection on Mac. Repeat the prescribed Codex re-pair and final cleanup, revoking the exact pairing granted during this run.

Keep the listener off and withhold phone input on HOLD. Missing provisioning, uncertain key or catalog state, failure to obtain a fresh matching fingerprint and exact approval, and ambiguous final revocation all keep the trial on HOLD. Physical acceptance requires both installed-device journeys, the prescribed capture order, the final cleanup and a full validator PASS for that run.

## Assemble and grade the evidence

Combine exactly `phone-claude.json`, `phone-after_relaunch.json`, and `phone-codex.json` into `device-observations.json` as one array. Keep all original per-stage files in place. The validator authenticates the final collector receipt with the separately recorded Codex digest and follows its predecessor links back to Claude. It compares the assembled observations to the authenticated receipts, checks the retained tool outputs and rederives the signed identity, launch PID and running executable. The same-boot collector invocation intervals and the Mac capture on each side establish freshness and stage order. Each following Mac record includes a `phone_check` linking the exact phone receipt to an independently collected process sample within that Mac capture. Preserve these records and samples for regrading. Each stage has its own collector launch identity, and `after_relaunch` must observe a different PID from Claude. Runs collected before these checks were present require fresh live evidence.

Keep the original `mac-<stage>.json` files in place in the same release-account-owned evidence directory with mode `0700`. Keep each file owned by that account with mode `0600` and preserve its original bytes. Use the **Capture / Guard** table from top to bottom to assemble `mac-service-observations.json` as an object with two arrays.

- Put `before_restart` and `after_restart` in `services`, in that order.
- Put every other row in `binds` in table order. The pre-restart entries are `helper_enabled`, `helper_terminated`, `keychain_denied`, `claude_before`, and `claude_enabled`. The post-restart entries are `claude_resumed`, `claude_disabled`, `codex_before`, `codex_enabled`, and `codex_disabled`.

Copy each full collector record into its array, including its original process, guard, recheck and provenance fields and its event anchor. The collector samples and rechecks the guard within each capture, even when consecutive rows use the same guard. At `helper_terminated`, the collector observes the probe helper's exit and the retirement of its guard channel from `helper_enabled`. At `codex_before`, it observes the distinct Codex helper and guard channel and verifies in that same capture that the channel active at `claude_disabled` is gone. The listener stays off across that replacement. A failed or missing capture is HOLD. Retain any failed output privately and follow [Cleanup and retry](#cleanup-and-retry).

The grader requires both retained guard outcomes. The denial must come from the sampled host with the helper stopped and fall between the initial listener sample and its recheck in `before_restart`. The refresh must come from the sampled signed helper on the same boot after the denial capture and the helper's start, and before `helper_enabled` begins. Its socket peer must match the sampled host, and the same guard channel must appear in both socket samples. The capture chain seals both outcomes. The collector retains only the fixed outcomes, process and capture identifiers, guard channel identifiers and timing. Keep raw logs, challenge data and review payloads out of the evidence. Report booleans alone leave the grade on HOLD, as do missing or crossed outcomes. Runs without the original outcomes require fresh live evidence.

The collector reduces each TCP sample to the installed PID, observation time, and socket rows with descriptor, socket generation, TCP state, local private IPv4 endpoint and peer port. The local endpoint and peer port are null when there is no corresponding endpoint in the trial's private IPv4 scope. The collector discards raw TCP tool output and phone addresses before writing successful or failed Mac captures. Older captures containing raw TCP output require a fresh live capture chain.

The grader checks the original bytes of `mac-codex_disabled.json` against the independently retained capture digest and verifies every Mac predecessor link back to `before_restart`. The final Disable capture seals both Codex attachment digests, the redacted revocation observation and the `codex_peer_retirement` comparison. It links to `mac-codex_enabled.json`, which binds the Codex iPhone receipt and the digest of `mac-codex_enabled-phone-processes.json`. The independently retained Codex iPhone receipt digest also authenticates the phone receipt chain and ties it to `codex_before`. A missing digest or a missing or changed final capture yields HOLD even when the assembled observations agree. Use the digest recorded at collection. If that record is unavailable, obtain fresh live evidence.

Retain `attachment-claude_initial.json`, `attachment-claude_reconnected.json`, `attachment-claude_resumed.json`, `attachment-codex_initial.json`, and `attachment-codex_reconnected.json` in the same directory as the Mac captures. Preserve their original bytes, mode `0600` and modification times. The retained Mac records for `after_restart`, `claude_disabled`, and `codex_disabled` include `attachment_sha256` maps for the receipts collected before those transitions. Copy those maps into `mac-service-observations.json` with the rest of each record. The two initial Claude receipts follow `claude_enabled` and the original signed phone launch, with the initial receipt preceding the reconnect and both preceding the Mac restart. Capture the resumed Claude attachment after its signed relaunch and `claude_resumed` bind capture and before Disable. The Codex receipts follow the signed Codex launch and the installed `codex_enabled` capture and precede the final Disable and revoke.

The attachment receipts contain the installed inventory target with its provider and managed operation ID, four attachment identifiers, redacted native events, TCP socket generation, timestamps, endpoint and collector references. Within each provider run, the initial and reconnected attachments share one native listener generation and resolve to the same live managed Session and Runtime. The resumed Claude attachment and the Codex run each use their own listener generation. Each provider's reconnect requires a fresh native connection, accepted socket, View and epoch.

The `native_trust` observations retain the Mac catalog's approved phone ID and decision, the iPhone's Keychain pin status and decision, and the SHA-256 digest of the authenticated Mac public identity. The Mac View and both native trust events share the same `trial_connection_id`, a fresh random UUIDv4 issued by the Mac in its final encrypted authorization acknowledgment. The collector requires its 32 lowercase hexadecimal digits and checks that every new connection has a different ID. The Noise transcript and the displayed pairing fingerprint stay out of native logs and retained evidence. Use the matching Mac and iPhone builds for a new capture. Earlier receipts with the old connection field yield HOLD. The phone event also carries the exact Session, Runtime, View and epoch. Each provider's initial receipt records fresh approval. Reconnect and Claude recovery must match that provider's initial phone ID and host pin digest, with an existing approval and matching pin. Before prompting for the resumed View, the collector checks both pre-restart receipts against their seals, original iPhone launch and Mac listener. It revalidates `mac-claude_before-phone-processes.json` against the original signed iPhone launch receipt and requires the relaunch receipt to link to that receipt for the same device with a new launch identity and PID. It applies the same checks as the grader for receipt timing, a fresh View and epoch on the same Runtime, and native trust. Missing, stale, conflicting, crossed, or fresh-pairing recovery evidence yields HOLD. Keep raw unified logs, hardware UDIDs, phone network addresses, terminal content, screenshots, keystrokes, credentials and keys out of the receipts. The collector discards its temporary phone log archive after extracting the redacted event.

A missing, conflicting, retired or crossed native View, a socket, listener or launch mismatch, or a late or altered receipt yields HOLD. Receipts without native trust or socket generation require fresh live evidence. Follow [Cleanup and retry](#cleanup-and-retry) if the original receipts are unavailable.

The final Mac capture retains the exact approved phone's opaque catalog ID, the confirmed revoked disposition, the original listener closure and the capture and process references. The closure links the owner generation in `codex_enabled` to the same owner instance at the next revision, when Disable closed that listener. The installed agent's unique revocation event must identify that closure and the phone from both Codex receipts. It must fall after both receipts and before the final capture began. Both PID-checked owner status samples must agree on the exact closure and the current owner revision. That revision may be higher than the closure revision after a retry. The guard channel must match `codex_enabled`, and the TCP samples must confirm that the original listener is gone and the listener remains off. Missing or conflicting closure or revocation evidence, a still-approved phone or a report-only cleanup claim yields HOLD. Keep raw logs, keys, fingerprints, terminal output and input out of the retained observation.

The grader repeats the peer comparison with the original sealed receipts and the final capture's structured `tcp_output` and `tcp_recheck` samples. The socket generation, descriptor, local listener endpoint and peer port identify each accepted socket in the installed process. A reused descriptor with a different socket generation is valid. Both accepted sockets must be absent from each sample. A socket in a closing TCP state is still present. The retained comparison records each receipt's generation, descriptor and peer port and the outcome for each sample. Keep the comparison in the private capture with the original structured samples. A missing comparison or one that disagrees with the grader yields HOLD.

Keep the collector's original `keychain-denial.json` in place in the private Mac capture directory with mode `0600`. Preserve its bytes and modification time. Copy the SHA-256 printed at collection into `keychain_denial.log_sha256`. The retained `mac-keychain_denied.json` seals the digest, inode and modification time. The first iPhone receipt also links to that Mac capture, and the final pinned iPhone receipt links back to the first.

The redacted receipt records the fixed event with its catalog outcome and error, PID and process start, boot and capture identifiers, native event time and the collector's monotonic observation time. The event must follow both `helper_terminated` and the Claude helper's start and precede the start of `keychain_denied`. The collector rechecks the listener, guard, owner status and process after the query. The emitting executable must match the installed agent checked by the collector. Keep raw unified logs, executable paths, phone identifiers, unrelated messages, credentials, Keychain material and terminal payloads out of the denial evidence.

The agent checks the revision of a catalog snapshot taken before the Keychain read when it records the denial. A failed or stale lookup produces `catalog=unconfirmed`. The collector and grader require `catalog=no_approved_phone` in the native event. An approval present at denial yields HOLD even if it is revoked before both status samples. Legacy events without a catalog outcome and windows with multiple denial events also yield HOLD.

After identity loading fails, the agent discards its prior pairing lookup and starts a fresh catalog read. Owner Status can report listener state while the pre-read snapshot is pending and report the failure while the fresh read is pending. The retained Mac capture records whether the lookup succeeded and whether an approved phone exists, using booleans. Both PID-checked status samples must agree on the owner generation.

| Native owner status samples during capture | Denial grade |
| --- | --- |
| Both show `pairing_catalog_confirmed` true, `pairing_unconfirmed` false and `paired_phone_present` false | Eligible for PASS when the native `AccessDenied` event confirms `catalog=no_approved_phone` and the unbound listener and remaining denial checks are verified |
| Either shows an existing approved phone | HOLD |
| Either shows an unconfirmed catalog lookup | HOLD |
| Either lacks catalog confirmation, including a delayed read or a cache cleared on Disable | HOLD |
| The owner generation changes between samples | HOLD |

Missing, unreadable, linked, replaced, altered, stale, generic-only, ambiguous or mismatched evidence yields HOLD. If the collector cannot obtain the event or the original receipt is unavailable, follow [Cleanup and retry](#cleanup-and-retry) for a fresh run.

Write a redacted report with schema set to 1 and the fields below. Set a boolean only after witnessing the corresponding outcome. Record opaque identifiers and connection states, with no terminal content or key material.

| Report field | Required contents |
| --- | --- |
| review, w3, artifacts | Exact manifest review and w3 objects. For artifacts, use mac and phone keys with their signed distribution digests. |
| phone, local_network_purpose, foreground_privacy_permission | The normalized redacted device alias, physical set to true, model, and ios_version. Record the effective purpose string and witnessed foreground permission. |
| signed_helper | identifier, team, cdhash, and the observed same_uid_non_helper_denied, fresh_activation, refreshed, termination_retired_guard, termination_closed_listener, termination_preserved_mac_view booleans. The grader also checks the retained denial and refresh in the Mac capture chain. |
| endpoints | The displayed address/port strings for helper_enabled, claude_enabled, claude_resumed, and codex_enabled. |
| mac_service_restart | before_pid, before_start, after_pid, after_start from the installed collector. |
| iphone_app_restart | before and after launch identities from the claude and after_relaunch phone observations. |
| keychain_denial | source set to installed_mac_native_host_static, native_error set to AccessDenied, pid, process_start, log_sha256, before_trusted_approval set to true, zero metadata_rows, views, grants, and listener_bound set to false. The grader verifies the catalog outcome in the retained native denial event and checks both retained native owner status samples. |
| keychain_recovery | Record `control_unclaimed` and include `post_restart_attachment` as described below. The grader obtains trust recovery from the sealed native attachment receipts. |
| providers | One record with stage claude and another with stage codex. Include session_id, runtime_id, reconnected_session_id, reconnected_runtime_id, initial_view, initial_epoch, reconnected_view, reconnected_epoch, zero preapproval_metadata_rows, non_submitting_marker set to x, one marker_deliveries, and the observations listed below. |
| source_lifecycle | source set to disposable_archive_launchd_tmux, command set to make check-runtime, exit set to 0, archive_sha256 set to the verified source archive digest and evidence_sha256 set to the digest of the original lifecycle report bytes. |
| Final status | listener_disabled_after_each_run, trial_pairing_revoked, mac_local_use_after_revoke. |

For each provider record selected_private_wifi, reachable, fingerprints_matched, exact_connection_approved, read_only_redraw, deliberately_acquired_control, mac_edit_after_disconnect, mac_tmux_continued, reconnect_redraw, no_second_runtime, no_input_replay, and no_automatic_control. For Codex also record explicit_phone_repair.

For each provider, use its initial and reconnect receipts to populate the corresponding Session, Runtime, View and epoch fields in `providers`. Copy `session_id`, `runtime_id`, `view_id`, `attachment_epoch`, `phone_launch_identity`, `mac_pid`, `mac_process_start` and `endpoint` from the resumed Claude receipt into `keychain_recovery.post_restart_attachment`. The validator compares the report to all five retained attachment receipts and verifies them against the signed iPhone launches and installed Mac listeners. The `trial_pairing_revoked` boolean corroborates the revocation sealed in the final capture.

Pass the original signed `phone.ipa` to the physical grader. Before grading device observations, the validator computes the IPA digest (SHA-256) and compares it with `phone.artifact_sha256` in the candidate manifest authenticated by the independently retained manifest digest. A missing, unreadable or mismatched IPA yields HOLD for both device-reported and LLDB signing evidence.

The grader opens the original private lifecycle report and authenticates its bytes against the independently retained binding and the reviewed archive digest in the manifest. It checks the macOS platform, tmux version, all lifecycle checks and successful cleanup. It also checks that the assembled `source_lifecycle` entry agrees with the authenticated evidence. Missing, changed, incomplete or stale source evidence yields HOLD even when the installed Mac and iPhone captures are valid.

~~~sh
w4 --validate-evidence "$W4_EVIDENCE/report.json" \
  --source-lifecycle-report "$W4_EVIDENCE/source-lifecycle.json" \
  --expected-source-lifecycle-binding-sha256 "$W4_SOURCE_LIFECYCLE_BINDING_SHA256" \
  --device-observations "$W4_EVIDENCE/device-observations.json" \
  --phone-capture-dir "$W4_EVIDENCE" \
  --expected-phone-receipt-sha256 "$W4_PHONE_CODEX_SHA256" \
  --phone-candidate "$CANDIDATE/phone.ipa" \
  --mac-service-observations "$W4_EVIDENCE/mac-service-observations.json" \
  --mac-capture-dir "$W4_EVIDENCE" \
  --expected-final-mac-capture-sha256 "$W4_FINAL_MAC_CAPTURE_SHA256" \
  --keychain-denial-observation "$W4_EVIDENCE/keychain-denial.json"
~~~

Record whether the validator returned PASS or HOLD in the usual evidence publication step. Retain the source lifecycle report, the installed Mac custody and service observations, and the signed physical iPhone observations as separate evidence. Passing source checks or the Mac custody preflight leaves physical acceptance on HOLD until the signed device run is complete and the full evidence validator returns PASS.
