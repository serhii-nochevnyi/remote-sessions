import CryptoKit
import Darwin
import Foundation
import os
import Security

private struct Ref: Codable, Equatable {
    let repository: String
    let pr: Int
    let base_ref: String
    let base: String
    let head_ref: String
    let head: String
    let tree: String
    let archive_sha256: String
}

private struct Review: Codable, Equatable {
    let source: Ref
    let artifact_ref: String
    let artifact_sha256: String

    private enum Keys: String, CodingKey {
        case repository, pr, base_ref, base, head_ref, head, tree, archive_sha256
        case artifact_ref, artifact_sha256
    }

    init(source: Ref, artifact_ref: String, artifact_sha256: String) {
        self.source = source
        self.artifact_ref = artifact_ref
        self.artifact_sha256 = artifact_sha256
    }

    init(from decoder: Decoder) throws {
        source = try Ref(from: decoder)
        let fields = try decoder.container(keyedBy: Keys.self)
        artifact_ref = try fields.decode(String.self, forKey: .artifact_ref)
        artifact_sha256 = try fields.decode(String.self, forKey: .artifact_sha256)
    }

    func encode(to encoder: Encoder) throws {
        try source.encode(to: encoder)
        var fields = encoder.container(keyedBy: Keys.self)
        try fields.encode(artifact_ref, forKey: .artifact_ref)
        try fields.encode(artifact_sha256, forKey: .artifact_sha256)
    }

    static func == (left: Self, right: Self) -> Bool {
        left.source == right.source
            && left.artifact_ref.utf8.elementsEqual(right.artifact_ref.utf8)
            && left.artifact_sha256 == right.artifact_sha256
    }
}

private struct Settings: Decodable {
    let source: Ref
    let review: Review?
    let team: String
    let reviewer_id: Int
    let worktree: String
    let graph: String
    let tools: [String: String]
    let expected_verifier_install_sha256: String
    let candidate_binding_public_key: Data?
}

private struct Gate: Decodable {
    struct Architecture: Decodable { let verdict: String }
    struct Code: Decodable {
        let phase: Int
        let pr: Int
        let head: String
        let base_commit: String
        let state: String
        let verdict: String
        let review_completeness: String
        let blocking_count: Int
        let artifact_ref: String
    }
    let required: Bool
    let ready: Bool
    let pr: Int
    let head: String
    let base_commit: String
    let verdict: Architecture
    let code_review: Code
}

private struct User: Decodable { let id: Int }
private struct Repository: Decodable { let full_name: String; let default_branch: String }
private struct Pull: Decodable, Equatable {
    struct Leg: Decodable, Equatable {
        struct Repo: Decodable, Equatable { let full_name: String }
        let ref: String
        let sha: String
        let repo: Repo
    }
    let number: Int
    let state: String
    let head: Leg
    let base: Leg
    let user: User

    static func == (left: Self, right: Self) -> Bool {
        left.number == right.number && left.state == right.state
            && left.head == right.head && left.base == right.base && left.user.id == right.user.id
    }
}

private struct GitRef: Decodable {
    struct Object: Decodable { let type: String; let sha: String }
    let object: Object
}

private struct MergedPull: Decodable {
    let merged: Bool
    let merge_commit_sha: String
    let head: Pull.Leg
    let base: Pull.Leg
}

private struct PullReview: Decodable {
    let id: Int
    let user: User
    let commit_id: String
    let state: String
    let body: String
    let author_association: String
    let submitted_at: Date?
}

private struct Approval: Decodable {
    let schema: String
    let review: Review
    let covers: Set<String>
    let expires_at: Date
}

private struct ReleaseAuthorization: Encodable {
    let schema = "remote-sessions.w4-release-authorization.v1"
    let review: Review
    let reviewer_id: Int
    let approval_id: Int
    let approval_body_sha256: String
    let expires_at: Int
}

private struct Challenge: Decodable {
    let op: String
    let nonce: [UInt8]
    let review: Review
}

private struct Verified: Encodable {
    let op = "verified"
    let nonce: [UInt8]
    let review: Review
}

private struct Hold: Error {
    let reason: String
    init(_ reason: String) { self.reason = reason }
}

private let repository = "serhii-nochevnyi/remote-sessions"
private let epic = "feat/direct-wi-fi-session-trial"
private let helperID = "dev.remotesessions.w4-review-helper"
private let outerAppID = "dev.remotesessions.app"
private let candidateBindingSchema = "remote-sessions.w4-candidate-binding.v1"
private let candidatePayloadLimit = 16 * 1024
private let candidateBindingLimit = 32 * 1024
private let hostGuardLifetime: TimeInterval = 30
private let deviceCoverage: Set<String> = [
    "snow_pin_and_transitive_lock", "upstream_vectors_and_bounded_framing",
    "apple_keychain_storage", "first_and_lost_pin_approval", "typed_lease_input", "default_denial",
]
private let decoder: JSONDecoder = {
    let decoder = JSONDecoder()
    decoder.dateDecodingStrategy = .iso8601
    return decoder
}()

private func require(_ condition: Bool, _ reason: String) throws {
    if !condition { throw Hold(reason) }
}

private func matches(_ value: String, _ pattern: String) -> Bool {
    value.range(of: pattern, options: .regularExpression) != nil
}

private func hex(_ digest: SHA256.Digest) -> String {
    digest.map { String(format: "%02x", $0) }.joined()
}

private func readBoundedFile(_ url: URL, max: Int) throws -> Data {
    let fd = open(url.path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
    try require(fd >= 0, "Verifier input unavailable")
    let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    defer { try? file.close() }
    var info = stat()
    try require(fstat(fd, &info) == 0 && info.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG)
        && info.st_size > 0 && info.st_size <= max, "Invalid verifier input file")
    let data = try file.read(upToCount: max + 1) ?? Data()
    try require(data.count == info.st_size, "Verifier input size changed")
    return data
}

private func hash(_ url: URL, max: Int) throws -> String {
    try hex(SHA256.hash(data: readBoundedFile(url, max: max)))
}

private func codeRequirement(_ expression: String) throws -> SecRequirement {
    var required: SecRequirement?
    guard SecRequirementCreateWithString(expression as CFString, [], &required) == errSecSuccess,
          let required else { throw Hold("Invalid installed signing requirement") }
    return required
}

@discardableResult
private func validateCode(_ url: URL, requirement: String, flags: SecCSFlags) throws -> SecStaticCode {
    let required = try codeRequirement(requirement)
    var code: SecStaticCode?
    guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
          SecStaticCodeCheckValidity(code, flags, required) == errSecSuccess
    else { throw Hold("Installed signing verification failed") }
    return code
}

private func requireRetainedEntry(_ url: URL, directory: Bool, allowsWritableParent: Bool = false) throws -> stat {
    let path = url.path
    var info = stat()
    try require(lstat(path, &info) == 0 && info.st_uid == 0
        && (info.st_mode & mode_t(S_IFMT)) == mode_t(directory ? S_IFDIR : S_IFREG)
        && (allowsWritableParent || info.st_mode & 0o022 == 0)
        && (directory || info.st_nlink == 1), "Verifier custody requires an administrator-owned installation: \(path)")
    if let acl = acl_get_link_np(path, ACL_TYPE_EXTENDED) {
        acl_free(UnsafeMutableRawPointer(acl))
        throw Hold("Extended ACL prevents proving verifier custody: \(path)")
    }
    try require(errno == ENOENT, "Could not inspect verifier custody ACL: \(path)")
    return info
}

private func requireInstalledCustody(_ app: URL, helper: URL, host: URL) throws {
    let applications = app.deletingLastPathComponent()
    let _ = try requireRetainedEntry(URL(fileURLWithPath: "/"), directory: true)
    let parent = try requireRetainedEntry(applications, directory: true, allowsWritableParent: true)
    let bundle = try requireRetainedEntry(app, directory: true)
    // On Macs where /Applications is writable by admin members, pin this app's
    // directory entry with the system immutable flag. The user flag is insufficient.
    try require(parent.st_mode & 0o022 == 0 || bundle.st_flags & UInt32(SF_IMMUTABLE) != 0,
        "An administrator must protect the staged app directory with chflags schg in writable /Applications")
    let _ = try requireRetainedEntry(app.appendingPathComponent("Contents"), directory: true)
    for executable in [helper, host] {
        let _ = try requireRetainedEntry(executable.deletingLastPathComponent(), directory: true)
        let _ = try requireRetainedEntry(executable, directory: false)
    }
}

private struct OuterAppIdentity: Decodable, Equatable {
    let identifier: String
    let team: String
    let cdhash: String
    let executable_sha256: String
}

private struct CandidatePayload: Decodable {
    let review: Review
    let outer: OuterAppIdentity

    init(from decoder: Decoder) throws {
        var fields = try decoder.unkeyedContainer()
        try require(try fields.decode(String.self) == candidateBindingSchema, "Unknown candidate binding version")
        var tuple = try fields.nestedUnkeyedContainer()
        let source = try Ref(repository: tuple.decode(String.self), pr: tuple.decode(Int.self),
            base_ref: tuple.decode(String.self), base: tuple.decode(String.self),
            head_ref: tuple.decode(String.self), head: tuple.decode(String.self),
            tree: tuple.decode(String.self), archive_sha256: tuple.decode(String.self))
        review = try Review(source: source, artifact_ref: tuple.decode(String.self),
            artifact_sha256: tuple.decode(String.self))
        var identity = try fields.nestedUnkeyedContainer()
        outer = try OuterAppIdentity(identifier: identity.decode(String.self), team: identity.decode(String.self),
            cdhash: identity.decode(String.self), executable_sha256: identity.decode(String.self))
        let artifactDigest = try fields.decode(String.self)
        try require(fields.isAtEnd && tuple.isAtEnd && identity.isAtEnd
            && matches(outer.cdhash, #"\A[0-9a-f]{40}\z"#)
            && matches(outer.executable_sha256, #"\A[0-9a-f]{64}\z"#)
            && matches(artifactDigest, #"\A[0-9a-f]{64}\z"#), "Invalid staged candidate payload")
    }
}

private struct SignedCandidate: Codable {
    let payload: Data
    let signature: Data
}

private struct InstalledCandidate {
    private let path: URL
    private let digest: String
    private let key: Curve25519.Signing.PublicKey
    private let expected: Review
    private let team: String

    init(settings: Settings, environment: [String: String]) throws {
        guard let review = settings.review, review.source == settings.source,
              let publicKey = settings.candidate_binding_public_key else {
            throw Hold("Signed candidate settings unavailable")
        }
        guard let recordPath = environment["W4_CANDIDATE_BINDING"], recordPath.hasPrefix("/"),
              let digest = environment["W4_CANDIDATE_BINDING_SHA256"], matches(digest, #"\A[0-9a-f]{64}\z"#)
        else { throw Hold("Start the review helper with the retained signed candidate binding") }
        self.path = URL(fileURLWithPath: recordPath)
        self.digest = digest
        self.key = try Curve25519.Signing.PublicKey(rawRepresentation: publicKey)
        self.expected = review
        self.team = settings.team
    }

    private func readRecord() throws -> Data {
        let data = try readBoundedFile(path, max: candidateBindingLimit)
        try require(hex(SHA256.hash(data: data)) == digest, "Retained candidate binding digest changed")
        return data
    }

    func verifyStartup(installedIdentity: (OuterAppIdentity) throws -> OuterAppIdentity,
        liveReview: () throws -> Review) throws -> Review {
        let signed = try decoder.decode(SignedCandidate.self, from: readRecord())
        try require(!signed.payload.isEmpty && signed.payload.count <= candidatePayloadLimit,
            "Invalid staged candidate payload size")
        try require(key.isValidSignature(signed.signature, for: signed.payload), "Staged candidate signature invalid")
        let candidate = try decoder.decode(CandidatePayload.self, from: signed.payload)
        try require(candidate.review == expected && candidate.outer.identifier == outerAppID
            && candidate.outer.team == team, "Staged candidate differs from the signed review settings")
        func checkInstalledIdentity() throws {
            try require(try installedIdentity(candidate.outer) == candidate.outer,
                "Installed Mac app identity differs from the staged candidate")
        }
        try checkInstalledIdentity()
        try require(try liveReview() == candidate.review, "Live review does not name this signed candidate")
        try checkInstalledIdentity()
        let _ = try readRecord()
        return candidate.review
    }

    func verifyRefresh(_ challenge: Challenge, installedIdentity: (OuterAppIdentity) throws -> OuterAppIdentity,
        liveReview: () throws -> Review) throws -> Review {
        try require(challenge.op == "challenge" && challenge.nonce.count == 32
            && challenge.review == expected, "Host challenge does not name this signed candidate")
        return try verifyStartup(installedIdentity: installedIdentity, liveReview: liveReview)
    }
}

private func codeHash(_ installed: SecStaticCode) throws -> String {
    var information: CFDictionary?
    guard SecCodeCopySigningInformation(installed, [], &information) == errSecSuccess,
          let info = information as? [String: Any],
          let digest = info[kSecCodeInfoUnique as String] as? Data, digest.count == 20
    else { throw Hold("Installed code CDHash unavailable") }
    return digest.map { String(format: "%02x", $0) }.joined()
}

private func validateRunningHelper(_ installed: SecStaticCode, requirement: String) throws {
    let cdhash = try codeHash(installed)
    let required = try codeRequirement("\(requirement) and cdhash H\"\(cdhash)\"")
    var running: SecCode?
    try require(SecCodeCopySelf([], &running) == errSecSuccess, "Running helper identity unavailable")
    guard let running, SecCodeCheckValidity(running, [], required) == errSecSuccess
    else { throw Hold("Running helper differs from the retained installed executable") }
}

private let requiredTools: Set<String> = [
    "bin/node", "bin/gh", "scripts/gate-trailer.cjs", "scripts/phase-code-review.cjs",
]

// Node's fallback package lookup can otherwise leave the verifier tree even
// with a fixed PATH. Include the same module boundary in child Node processes.
private let nodeModuleBoundary = """
import { registerHooks } from 'node:module';
import { pathToFileURL } from 'node:url';
const retained = pathToFileURL(process.env.W4_VERIFIER_ROOT + '/').href;
registerHooks({
    resolve(specifier, context, nextResolve) {
        const result = nextResolve(specifier, context);
        if (!result.url.startsWith('node:') && !result.url.startsWith(retained)) {
            throw new Error('Module is outside verifier custody');
        }
        return result;
    },
});
"""

private func verifyToolTree(_ tools: URL, digests: [String: String], retained: Bool) throws {
    try require(requiredTools.isSubset(of: digests.keys), "Packaged verifier is incomplete")
    var actual = Set<String>()
    func visit(_ directory: URL, prefix: String) throws {
        if retained { let _ = try requireRetainedEntry(directory, directory: true) }
        let entries = try FileManager.default.contentsOfDirectory(at: directory,
            includingPropertiesForKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey])
        for file in entries {
            let item = try file.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey])
            try require(item.isSymbolicLink == false, "Unexpected verifier symlink")
            let name = prefix + file.lastPathComponent
            if item.isDirectory == true {
                try visit(file, prefix: name + "/")
            } else {
                if retained { let _ = try requireRetainedEntry(file, directory: false) }
                guard let digest = digests[name], item.isRegularFile == true,
                      try hash(file, max: 256 * 1024 * 1024) == digest
                else { throw Hold("Packaged verifier identity changed: \(name)") }
                actual.insert(name)
            }
        }
    }
    try visit(tools, prefix: "")
    try require(actual == Set(digests.keys), "Packaged verifier is incomplete")
}

private func verifyReviewContext(_ settings: Settings, home: String) throws {
    let installation = URL(fileURLWithPath: home)
        .appendingPathComponent(".codex/agents/.shipyard-manifest.json")
    let installerDigest = try hash(installation, max: 2 * 1024 * 1024)
    try require(installerDigest == settings.expected_verifier_install_sha256,
        "Verifier installation differs from the release-authorized digest")
    for (path, label) in [(settings.worktree, "checkout"), (settings.graph, "graph")] {
        var directory: ObjCBool = false
        let manager = FileManager.default
        try require(path.hasPrefix("/") && manager.fileExists(atPath: path, isDirectory: &directory)
            && directory.boolValue && manager.isExecutableFile(atPath: path),
            "Signed review \(label) unavailable in this login")
    }
}

private final class Verifier {
    private enum Tool { case gh, node, git }
    let settings: Settings
    let tools: URL
    let home: String
    private let retainedTools: Bool

    init(settings: Settings, executable: URL, installed: Bool, authorityTools: URL? = nil) throws {
        self.settings = settings
        self.retainedTools = installed || authorityTools != nil
        guard geteuid() != 0, let account = getpwuid(geteuid()), let dir = account.pointee.pw_dir
        else { throw Hold("A logged-in release account is required") }
        self.home = String(cString: dir)
        let parent = executable.deletingLastPathComponent()
        if installed {
            let contents = parent.deletingLastPathComponent()
            self.tools = contents.appendingPathComponent("Resources/W4Verifier", isDirectory: true)
            try require(parent.lastPathComponent == "Helpers" && contents.lastPathComponent == "Contents"
                && executable.lastPathComponent == "w4-review-helper", "Use the helper in the signed Mac app")
        } else if let authorityTools {
            self.tools = authorityTools
        } else {
            try require(parent.lastPathComponent == "outputs" && executable.lastPathComponent == "preflight",
                "Use the staged candidate preflight")
            self.tools = parent.deletingLastPathComponent().appendingPathComponent("W4Verifier", isDirectory: true)
        }
        try require(settings.source.repository == repository && settings.source.head_ref == epic
            && settings.source.pr > 0 && settings.reviewer_id > 0
            && matches(settings.team, #"\A[A-Z0-9]{10}\z"#), "Invalid release settings")
    }

    private func run(_ tool: Tool, _ args: [String], limit: Int = 2 * 1024 * 1024) throws -> Data {
        let child = Process()
        child.currentDirectoryURL = URL(fileURLWithPath: settings.worktree, isDirectory: true)
        switch tool {
        case .gh:
            child.executableURL = tools.appendingPathComponent("bin/gh")
            child.currentDirectoryURL = tools
        case .node: child.executableURL = tools.appendingPathComponent("bin/node")
        case .git: child.executableURL = URL(fileURLWithPath: "/usr/bin/git")
        }
        child.arguments = args
        let boundary = Data(nodeModuleBoundary.utf8).base64EncodedString()
        child.environment = [
            "PATH": tools.appendingPathComponent("bin").path + ":/usr/bin:/bin",
            "NODE_OPTIONS": "--no-global-search-paths --no-addons --import=data:text/javascript;base64,\(boundary)",
            "W4_VERIFIER_ROOT": tools.path,
            "HOME": home, "CODEX_HOME": home + "/.codex", "SHIPYARD_RUNTIME": "codex",
            "GH_HOST": "github.com", "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1",
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_NO_REPLACE_OBJECTS": "1",
            "GIT_OPTIONAL_LOCKS": "0", "GIT_TERMINAL_PROMPT": "0", "LC_ALL": "C",
            "GIT_CONFIG_COUNT": "2", "GIT_CONFIG_KEY_0": "core.fsmonitor", "GIT_CONFIG_VALUE_0": "false",
            "GIT_CONFIG_KEY_1": "core.hooksPath", "GIT_CONFIG_VALUE_1": "/dev/null",
        ]
        let output = Pipe()
        child.standardOutput = output
        child.standardInput = FileHandle.nullDevice
        child.standardError = FileHandle.nullDevice
        try child.run()
        let deadline = DispatchWorkItem {
            if child.isRunning { kill(child.processIdentifier, SIGKILL) }
        }
        DispatchQueue.global().asyncAfter(deadline: .now() + .seconds(25), execute: deadline)
        defer { deadline.cancel() }
        var data = Data()
        let read = output.fileHandleForReading
        defer { try? read.close() }
        while let chunk = try read.read(upToCount: 65536), !chunk.isEmpty {
            if chunk.count > limit - data.count {
                if child.isRunning { kill(child.processIdentifier, SIGKILL) }
                throw Hold("Verifier result exceeded its bound")
            }
            data.append(chunk)
        }
        child.waitUntilExit()
        try require(child.terminationStatus == 0, "Trusted verifier command failed")
        return data
    }

    private func api<T: Decodable>(_ resource: String, paginated: Bool = false) throws -> T {
        let flags = paginated ? ["--paginate", "--slurp"] : []
        return try decoder.decode(T.self, from: run(.gh,
            ["api", "--hostname", "github.com"] + flags + [resource]))
    }

    private func git(_ args: [String], limit: Int = 4096) throws -> Data {
        try run(.git, ["-c", "core.attributesFile=/dev/null"] + args, limit: limit)
    }

    private func validateLive(_ pull: Pull, repo: Repository) throws {
        let s = settings.source
        try require(repo.full_name == repository && repo.default_branch == s.base_ref
            && matches(s.base_ref, #"\A[A-Za-z0-9][A-Za-z0-9._/-]*\z"#)
            && pull.number == s.pr && pull.state == "open"
            && pull.head.repo.full_name == repository && pull.base.repo.full_name == repository
            && pull.head.ref == s.head_ref && pull.base.ref == s.base_ref
            && pull.head.sha == s.head && pull.base.sha == s.base, "Live PR identity changed")
        for (ref, oid) in [(s.base_ref, s.base), (s.head_ref, s.head)] {
            let live: GitRef = try api("repos/\(repository)/git/ref/heads/\(ref)")
            try require(live.object.type == "commit" && live.object.sha == oid, "Live branch moved")
        }
    }

    func installedIdentity(executable: URL, expected: OuterAppIdentity) throws -> OuterAppIdentity {
        let contents = executable.deletingLastPathComponent().deletingLastPathComponent()
        let app = contents.deletingLastPathComponent()
        try require(app.path == "/Applications/Remote Sessions.app", "Use the installed Mac application")
        let host = contents.appendingPathComponent("Resources/host-agent")
        try requireInstalledCustody(app, helper: executable, host: host)
        let anchor = "anchor apple generic and certificate leaf[subject.OU] = \"\(settings.team)\""
        let binaries = contents.appendingPathComponent("MacOS")
        let _ = try requireRetainedEntry(contents.appendingPathComponent("Info.plist"), directory: false)
        let _ = try requireRetainedEntry(binaries, directory: true)
        guard let main = Bundle(url: app)?.executableURL, main.deletingLastPathComponent().path == binaries.path
        else { throw Hold("Installed Mac app executable unavailable") }
        let _ = try requireRetainedEntry(main, directory: false)
        let outer = try validateCode(app,
            requirement: "\(anchor) and identifier \"\(outerAppID)\" and cdhash H\"\(expected.cdhash)\"",
            flags: SecCSFlags(rawValue: UInt32(kSecCSStrictValidate | kSecCSCheckNestedCode)))
        let requirement = "\(anchor) and identifier \"\(helperID)\""
        let installed = try validateCode(executable, requirement: requirement,
            flags: SecCSFlags(rawValue: UInt32(kSecCSStrictValidate)))
        try validateRunningHelper(installed, requirement: requirement)
        try validateCode(host,
            requirement: "\(anchor) and identifier \"dev.remotesessions.w4-host-agent\"",
            flags: SecCSFlags(rawValue: UInt32(kSecCSStrictValidate)))
        return try OuterAppIdentity(identifier: outerAppID, team: settings.team, cdhash: codeHash(outer),
            executable_sha256: hash(main, max: 256 * 1024 * 1024))
    }

    func verify() throws -> Review {
        try authenticate().review
    }

    func authenticate() throws -> ReleaseAuthorization {
        let source = settings.source
        for oid in [source.head, source.base, source.tree] {
            try require(matches(oid, #"\A[0-9a-f]{40}\z"#), "Invalid source object ID")
        }
        try require(matches(source.archive_sha256, #"\A[0-9a-f]{64}\z"#), "Invalid archive digest")
        try verifyReviewContext(settings, home: home)
        try verifyToolTree(tools, digests: settings.tools, retained: retainedTools)
        let path = "repos/\(repository)/pulls/\(source.pr)"
        let repo: Repository = try api("repos/\(repository)")
        let pull: Pull = try api(path)
        try validateLive(pull, repo: repo)
        let w3: MergedPull = try api("repos/\(repository)/pulls/190")
        try require(w3.merged && w3.base.ref == source.base_ref && w3.base.repo.full_name == repository
            && w3.head.ref == "feat/reliable-local-mac-product-release-clean" && w3.head.repo.full_name == repository
            && matches(w3.merge_commit_sha, #"\A[0-9a-f]{40}\z"#), "Installed-service integration is not landed")
        let _ = try git(["merge-base", "--is-ancestor", w3.merge_commit_sha, source.base])
        let _ = try git(["merge-base", "--is-ancestor", w3.merge_commit_sha, source.head])
        let actualHead = try git(["rev-parse", "HEAD"])
        let actualTree = try git(["rev-parse", "\(source.head)^{tree}"])
        let branch = try git(["symbolic-ref", "--short", "HEAD"])
        let status = try git(["status", "--porcelain", "--untracked-files=all"])
        try require(actualHead == Data((source.head + "\n").utf8)
            && actualTree == Data((source.tree + "\n").utf8)
            && branch == Data((source.head_ref + "\n").utf8) && status.isEmpty,
            "The reviewed epic checkout changed")
        let archive = try git(["archive", "--format=tar", source.head], limit: 128 * 1024 * 1024)
        try require(hex(SHA256.hash(data: archive)) == source.archive_sha256, "The reviewed archive changed")
        let proof = try decoder.decode(Gate.self, from: run(.node, [
            tools.appendingPathComponent("scripts/gate-trailer.cjs").path,
            "verify", String(source.pr), "--worktree", settings.worktree, "--graph", settings.graph,
        ]))
        let code = proof.code_review
        try require(proof.required && proof.ready && proof.verdict.verdict == "conform"
            && proof.pr == source.pr && proof.head == source.head && proof.base_commit == source.base
            && code.state == "current" && code.verdict == "pass" && code.review_completeness == "complete"
            && code.blocking_count == 0 && code.phase == 4
            && code.pr == source.pr && code.head == source.head && code.base_commit == source.base
            && code.artifact_ref.hasPrefix("/"), "Current complete architecture and code review required")
        let artifact = URL(fileURLWithPath: code.artifact_ref)
        let sealed = try hash(artifact, max: 16 * 1024 * 1024)
        let reviewed = Review(source: source, artifact_ref: code.artifact_ref, artifact_sha256: sealed)
        try require(settings.review == nil || settings.review == reviewed, "The sealed review changed")
        let pages: [[PullReview]] = try api(path + "/reviews?per_page=100", paginated: true)
        let reviews = pages.flatMap { $0 }.filter {
            $0.user.id == settings.reviewer_id && $0.state != "COMMENTED" && $0.state != "PENDING"
        }
        guard let approval = reviews.max(by: { $0.id < $1.id }),
              approval.state == "APPROVED", approval.commit_id == source.head,
              approval.user.id != pull.user.id,
              ["OWNER", "MEMBER", "COLLABORATOR"].contains(approval.author_association),
              let submitted = approval.submitted_at
        else { throw Hold("Authorized independent current-head approval unavailable") }
        let approvalBody = Data(approval.body.utf8)
        let approvalData = try decoder.decode(Approval.self, from: approvalBody)
        try require(approvalData.schema == "remote-sessions.w4-independent-review.v1"
            && approvalData.review == reviewed && approvalData.covers == deviceCoverage
            && submitted <= Date() && approvalData.expires_at > Date(),
            "Independent review is expired or does not bind this exact source and coverage")
        let newest: [[PullReview]] = try api(path + "/reviews?per_page=100", paginated: true)
        guard let latestApproval = newest.flatMap({ $0 }).filter({
            $0.user.id == settings.reviewer_id && $0.state != "COMMENTED" && $0.state != "PENDING"
        }).max(by: { $0.id < $1.id }), latestApproval.id == approval.id
        else { throw Hold("Independent approval changed during verification") }
        try require(latestApproval.state == approval.state && latestApproval.body.utf8.elementsEqual(approvalBody)
            && latestApproval.user.id == approval.user.id && latestApproval.commit_id == approval.commit_id
            && latestApproval.author_association == approval.author_association
            && latestApproval.submitted_at == approval.submitted_at,
            "Independent approval changed during verification")
        let currentRepo: Repository = try api("repos/\(repository)")
        let latest: Pull = try api(path)
        try require(latest == pull, "The live PR changed during verification")
        try validateLive(latest, repo: currentRepo)
        let lastDigest = try hash(artifact, max: 16 * 1024 * 1024)
        try require(lastDigest == sealed, "The sealed review changed during verification")
        try require(approvalData.expires_at.timeIntervalSinceNow > hostGuardLifetime,
            "Independent approval cannot cover the host guard lifetime")
        return ReleaseAuthorization(review: reviewed, reviewer_id: approval.user.id, approval_id: approval.id,
            approval_body_sha256: hex(SHA256.hash(data: approvalBody)),
            expires_at: Int(approvalData.expires_at.timeIntervalSince1970))
    }
}

#if !W4_PREFLIGHT
private final class Socket {
    let file: FileHandle
    let peerPID: pid_t

    init(home: String) throws {
        let path = home + "/Library/Application Support/dev.remotesessions.app/run/agent.sock"
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        try require(fd >= 0, "Private review socket unavailable")
        var kept = false
        defer { if !kept { close(fd) } }
        var address = sockaddr_un()
        address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = path.utf8CString
        try require(bytes.count <= MemoryLayout.size(ofValue: address.sun_path), "Private socket path is too long")
        try require(fcntl(fd, F_SETFD, FD_CLOEXEC) == 0, "Could not secure the review socket descriptor")
        var one: Int32 = 1
        var deadline = timeval(tv_sec: 31, tv_usec: 0)
        try require(setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size)) == 0
            && setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &deadline, socklen_t(MemoryLayout<timeval>.size)) == 0
            && setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &deadline, socklen_t(MemoryLayout<timeval>.size)) == 0,
            "Could not bound the review socket")
        withUnsafeMutableBytes(of: &address.sun_path) { storage in
            for index in bytes.indices { storage[index] = UInt8(bitPattern: bytes[index]) }
        }
        let result = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        try require(result == 0, "Installed agent did not accept a private connection")
        var uid: uid_t = 0
        var gid: gid_t = 0
        try require(getpeereid(fd, &uid, &gid) == 0 && uid == geteuid(), "Private socket owner changed")
        var pid: pid_t = 0
        var pidSize = socklen_t(MemoryLayout<pid_t>.size)
        try require(getsockopt(fd, 0, LOCAL_PEERPID, &pid, &pidSize) == 0
            && pidSize == socklen_t(MemoryLayout<pid_t>.size) && pid > 0, "Private review socket peer unavailable")
        peerPID = pid
        file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        kept = true
    }

    func write(_ data: Data) throws {
        try file.write(contentsOf: data + Data([10]))
    }

    func read<T: Decodable>(_ type: T.Type) throws -> T {
        var line = Data()
        while line.count < 65536 {
            guard let byte = try file.read(upToCount: 1), !byte.isEmpty
            else { throw Hold("Private review channel closed") }
            if byte == Data([10]) { return try decoder.decode(type, from: line) }
            line.append(byte)
        }
        throw Hold("Private review reply exceeded its bound")
    }
}

private struct Status: Decodable { let op: String }
#endif

private func executableURL() throws -> URL {
    var size: UInt32 = 4096
    var buffer = [CChar](repeating: 0, count: Int(size))
    try require(_NSGetExecutablePath(&buffer, &size) == 0, "Review helper executable path unavailable")
    return URL(fileURLWithPath: String(cString: buffer))
}

private func authorizeRelease(executable: URL) throws {
    let root = URL(fileURLWithPath: "/", isDirectory: true)
    let library = root.appendingPathComponent("Library", isDirectory: true)
    let kit = library.appendingPathComponent("RemoteSessionsW4ReleaseKit", isDirectory: true)
    let authority = kit.appendingPathComponent("w4-release-authority")
    try require(executable.path == authority.path, "Use the administrator's installed release authority")
    for directory in [root, library, kit] {
        let _ = try requireRetainedEntry(directory, directory: true)
    }
    let _ = try requireRetainedEntry(authority, directory: false)
    let inputLimit = 2 * 1024 * 1024
    var configuration = Data()
    while let chunk = try FileHandle.standardInput.read(upToCount: inputLimit + 1 - configuration.count),
          !chunk.isEmpty {
        configuration.append(chunk)
        try require(configuration.count <= inputLimit, "Release authority settings exceed their bound")
    }
    let settings = try decoder.decode(Settings.self, from: configuration)
    try require(settings.candidate_binding_public_key == nil, "External authorization cannot take a candidate signing key")
    let tools = kit.appendingPathComponent("W4Verifier", isDirectory: true)
    let verifier = try Verifier(settings: settings, executable: executable, installed: false, authorityTools: tools)
    let result = try JSONEncoder().encode(verifier.authenticate())
    try FileHandle.standardOutput.write(contentsOf: result + Data([10]))
}

@main
private struct Main {
    static func main() {
        do {
            try require(CommandLine.arguments.count == 1, "The release helper takes no arguments")
            #if W4_CUSTODY_TEST
            try testCustody()
            #elseif W4_BINDING_SIGNER
            try signCandidate()
            #elseif W4_BINDING_TEST
            try testCandidateBinding()
            #elseif W4_RELEASE_AUTHORITY
            try authorizeRelease(executable: executableURL())
            #else
            let executable = try executableURL()
            let settings = try releaseSettings()
            #if W4_PREFLIGHT
            let verifier = try Verifier(settings: settings, executable: executable, installed: false)
            #if W4_PREFLIGHT_TEST
            try verifyToolTree(verifier.tools, digests: settings.tools, retained: false)
            guard let review = settings.review else { throw Hold("Missing fixture review") }
            #else
            let review = try verifier.verify()
            #endif
            let result = try JSONEncoder().encode(review)
            try FileHandle.standardOutput.write(contentsOf: result + Data([10]))
            #else
            let candidate = try InstalledCandidate(settings: settings, environment: ProcessInfo.processInfo.environment)
            let verifier = try Verifier(settings: settings, executable: executable, installed: true)
            let installedIdentity = { try verifier.installedIdentity(executable: executable, expected: $0) }
            let _ = try candidate.verifyStartup(installedIdentity: installedIdentity, liveReview: verifier.verify)
            let socket = try Socket(home: verifier.home)
            try socket.write(Data(#"{"w4_review":{"op":"guard"}}"#.utf8))
            var acknowledgements = 0
            while true {
                let challenge = try socket.read(Challenge.self)
                let review = try candidate.verifyRefresh(challenge, installedIdentity: installedIdentity,
                    liveReview: verifier.verify)
                try socket.write(JSONEncoder().encode(Verified(nonce: challenge.nonce, review: review)))
                let status = try socket.read(Status.self)
                try require(status.op == "active", "Installed host denied review authorization")
                if acknowledgements == 1 {
                    os_log("Wi-Fi trial review guard refreshed for host PID %{public}d", socket.peerPID)
                }
                print(acknowledgements == 0 ? "W4 review guard activated" : "W4 review guard refreshed")
                fflush(stdout)
                acknowledgements += 1
                Thread.sleep(forTimeInterval: 2)
                try socket.write(Data(#"{"op":"refresh"}"#.utf8))
            }
            #endif
            #endif
        } catch {
            let reason = (error as? Hold)?.reason ?? "Required release or installed review data unavailable"
            FileHandle.standardError.write(Data("W4 review HOLD (\(reason))\n".utf8))
            exit(2)
        }
    }
}

#if W4_BINDING_SIGNER
private func signCandidate() throws {
    let key = Curve25519.Signing.PrivateKey()
    let stdout = FileHandle.standardOutput
    try stdout.write(contentsOf: key.publicKey.rawRepresentation.base64EncodedData() + Data([10]))
    let stdin = FileHandle.standardInput
    var payload = Data()
    while let chunk = try stdin.read(upToCount: candidatePayloadLimit + 1 - payload.count), !chunk.isEmpty {
        payload.append(chunk)
        try require(payload.count <= candidatePayloadLimit, "Invalid candidate signing input")
    }
    try require(!payload.isEmpty, "Invalid candidate signing input")
    let signed = try SignedCandidate(payload: payload, signature: key.signature(for: payload))
    try stdout.write(contentsOf: JSONEncoder().encode(signed))
}
#endif

#if W4_BINDING_TEST
private struct CandidateObservation: Decodable {
    let installed: OuterAppIdentity
    let installed_after_review: OuterAppIdentity?
    let live: Review
    let challenge: Challenge?
    let review_home: String?
}

private func testCandidateBinding() throws {
    let settings = try releaseSettings()
    let candidate = try InstalledCandidate(settings: settings, environment: ProcessInfo.processInfo.environment)
    while let line = readLine() {
        let observation = try decoder.decode(CandidateObservation.self, from: Data(line.utf8))
        var installed = observation.installed
        let installedIdentity: (OuterAppIdentity) throws -> OuterAppIdentity = { _ in installed }
        let liveReview = {
            if let home = observation.review_home { try verifyReviewContext(settings, home: home) }
            installed = observation.installed_after_review ?? installed
            return observation.live
        }
        if let challenge = observation.challenge {
            let _ = try candidate.verifyRefresh(challenge, installedIdentity: installedIdentity,
                liveReview: liveReview)
        } else {
            let _ = try candidate.verifyStartup(installedIdentity: installedIdentity, liveReview: liveReview)
        }
        try FileHandle.standardOutput.write(contentsOf: Data("PASS\n".utf8))
    }
}
#endif

#if W4_CUSTODY_TEST
private func expectHold(_ operation: () throws -> Void) throws {
    do { try operation() }
    catch is Hold { return }
    throw Hold("Invalid fixture unexpectedly passed")
}

private func testCustody() throws {
    let manager = FileManager.default
    let root = manager.temporaryDirectory.appendingPathComponent("w4-custody-\(UUID().uuidString)")
    try manager.createDirectory(at: root, withIntermediateDirectories: false,
        attributes: [.posixPermissions: 0o700])
    defer { try? manager.removeItem(at: root) }
    let helper = root.appendingPathComponent("w4-review-helper")
    let original = Data("verified bytes".utf8)
    let replacement = Data("replaced bytes".utf8)
    try original.write(to: helper)
    let originalDigest = hex(SHA256.hash(data: original))
    try require(hash(helper, max: 1024) == originalDigest, "Original installed bytes did not match")
    try manager.setAttributes([.posixPermissions: 0o555], ofItemAtPath: helper.path)
    // Same-UID ownership can replace this executable even though its mode is 0555.
    try expectHold { _ = try requireRetainedEntry(helper, directory: false) }
    try replacement.write(to: helper, options: .atomic)
    try expectHold { _ = try requireRetainedEntry(helper, directory: false) }
    try require(hash(helper, max: 1024) != originalDigest, "Replaced installed bytes matched the original")

    let tools = root.appendingPathComponent("W4Verifier")
    var digests: [String: String] = [:]
    for name in requiredTools {
        let file = tools.appendingPathComponent(name)
        try manager.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        try original.write(to: file)
        digests[name] = try hash(file, max: 1024)
    }
    try verifyToolTree(tools, digests: digests, retained: false)
    try expectHold { try verifyToolTree(tools, digests: digests, retained: true) }
    for name in requiredTools {
        let file = tools.appendingPathComponent(name)
        try replacement.write(to: file, options: .atomic)
        try expectHold { try verifyToolTree(tools, digests: digests, retained: false) }
        try manager.removeItem(at: file)
        try manager.createSymbolicLink(at: file, withDestinationURL: helper)
        try expectHold { try verifyToolTree(tools, digests: digests, retained: false) }
        try manager.removeItem(at: file)
        try original.write(to: file)
    }
}
#endif

private func releaseSettings() throws -> Settings {
    #if W4_RELEASE_SETTINGS
    guard let data = Data(base64Encoded: reviewSettingsBase64) else {
        throw Hold("Invalid signed release configuration")
    }
    return try decoder.decode(Settings.self, from: data)
    #else
    throw Hold("Missing signed release configuration")
    #endif
}
