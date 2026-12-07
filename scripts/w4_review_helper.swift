import CryptoKit
import Darwin
import Foundation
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

private func hash(_ url: URL, max: Int) throws -> String {
    let attrs = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey])
    guard attrs.isRegularFile == true, attrs.isSymbolicLink == false, let size = attrs.fileSize,
          size > 0, size <= max else { throw Hold("Invalid verifier input file") }
    return hex(SHA256.hash(data: try Data(contentsOf: url, options: .mappedIfSafe)))
}

private func validateCode(_ url: URL, requirement: String, flags: UInt32) throws {
    var code: SecStaticCode?
    var required: SecRequirement?
    guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
          SecRequirementCreateWithString(requirement as CFString, [], &required) == errSecSuccess,
          let required,
          SecStaticCodeCheckValidity(code, SecCSFlags(rawValue: flags), required) == errSecSuccess
    else { throw Hold("Installed signing verification failed") }
}

private final class Verifier {
    let settings: Settings
    let tools: URL
    let home: String

    init(settings: Settings, executable: URL) throws {
        self.settings = settings
        guard geteuid() != 0, let account = getpwuid(geteuid()), let dir = account.pointee.pw_dir
        else { throw Hold("A logged-in release account is required") }
        self.home = String(cString: dir)
        let parent = executable.deletingLastPathComponent()
        #if W4_PREFLIGHT
        self.tools = parent.appendingPathComponent("W4Verifier", isDirectory: true)
        #else
        let contents = parent.deletingLastPathComponent()
        self.tools = contents.appendingPathComponent("Resources/W4Verifier", isDirectory: true)
        try require(parent.lastPathComponent == "Helpers" && contents.lastPathComponent == "Contents"
            && executable.lastPathComponent == "w4-review-helper", "Use the helper in the signed Mac app")
        #endif
        try require(settings.source.repository == repository && settings.source.head_ref == epic
            && settings.source.pr > 0 && settings.reviewer_id > 0
            && matches(settings.team, #"\A[A-Z0-9]{10}\z"#), "Invalid release settings")

    }

    private func verifyTools() throws {
        let installation = URL(fileURLWithPath: home)
            .appendingPathComponent(".codex/agents/.shipyard-manifest.json")
        let installerDigest = try hash(installation, max: 2 * 1024 * 1024)
        try require(installerDigest == settings.expected_verifier_install_sha256,
            "Verifier installation differs from the release-authorized digest")
        let manager = FileManager.default
        guard let entries = manager.enumerator(at: tools,
              includingPropertiesForKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey])
        else { throw Hold("Packaged verifier unavailable") }
        var actual = Set<String>()
        for case let file as URL in entries {
            let item = try file.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey])
            try require(item.isSymbolicLink == false, "Unexpected verifier symlink")
            if item.isDirectory == true { continue }
            let name = String(file.path.dropFirst(tools.path.count + 1))
            guard let digest = settings.tools[name], item.isRegularFile == true,
                  try hash(file, max: 256 * 1024 * 1024) == digest
            else { throw Hold("Packaged verifier identity changed") }
            actual.insert(name)
        }
        try require(actual == Set(settings.tools.keys)
            && ["bin/node", "bin/gh", "scripts/gate-trailer.cjs", "scripts/phase-code-review.cjs"]
                .allSatisfy(actual.contains), "Packaged verifier is incomplete")
    }

    private func run(_ program: URL, _ args: [String], limit: Int = 2 * 1024 * 1024) throws -> Data {
        let child = Process()
        child.executableURL = program
        child.arguments = args
        child.currentDirectoryURL = URL(fileURLWithPath: settings.worktree, isDirectory: true)
        child.environment = [
            "PATH": tools.appendingPathComponent("bin").path + ":/usr/bin:/bin",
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
        return try decoder.decode(T.self, from: run(tools.appendingPathComponent("bin/gh"),
            ["api", "--hostname", "github.com"] + flags + [resource]))
    }

    private func git(_ args: [String], limit: Int = 4096) throws -> Data {
        try run(URL(fileURLWithPath: "/usr/bin/git"), ["-c", "core.attributesFile=/dev/null"] + args, limit: limit)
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

    func verify(executable: URL) throws -> Review {
        let source = settings.source
        for oid in [source.head, source.base, source.tree] {
            try require(matches(oid, #"\A[0-9a-f]{40}\z"#), "Invalid source object ID")
        }
        try require(matches(source.archive_sha256, #"\A[0-9a-f]{64}\z"#), "Invalid archive digest")
        #if !W4_PREFLIGHT
        let contents = executable.deletingLastPathComponent().deletingLastPathComponent()
        let app = contents.deletingLastPathComponent()
        try require(app.path == "/Applications/Remote Sessions.app", "Use the installed Mac application")
        let anchor = "anchor apple generic and certificate leaf[subject.OU] = \"\(settings.team)\""
        try validateCode(app, requirement: "\(anchor) and identifier \"dev.remotesessions.app\"",
            flags: kSecCSStrictValidate | kSecCSCheckNestedCode)
        try validateCode(executable, requirement: "\(anchor) and identifier \"\(helperID)\"",
            flags: kSecCSStrictValidate)
        try validateCode(contents.appendingPathComponent("Resources/host-agent"),
            requirement: "\(anchor) and identifier \"dev.remotesessions.w4-host-agent\"",
            flags: kSecCSStrictValidate)
        #endif
        try verifyTools()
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
        let proof = try decoder.decode(Gate.self, from: run(tools.appendingPathComponent("bin/node"), [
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
        let approvalData = try decoder.decode(Approval.self, from: Data(approval.body.utf8))
        try require(approvalData.schema == "remote-sessions.w4-independent-review.v1"
            && approvalData.review == reviewed && approvalData.covers == deviceCoverage
            && submitted <= Date() && approvalData.expires_at > Date(),
            "Independent review is expired or does not bind this exact source and coverage")
        let latest: Pull = try api(path)
        try require(latest == pull, "The live PR changed during verification")
        try validateLive(latest, repo: repo)
        let newest: [[PullReview]] = try api(path + "/reviews?per_page=100", paginated: true)
        guard let latestApproval = newest.flatMap({ $0 }).filter({
            $0.user.id == settings.reviewer_id && $0.state != "COMMENTED" && $0.state != "PENDING"
        }).max(by: { $0.id < $1.id }), latestApproval.id == approval.id
        else { throw Hold("Independent approval changed during verification") }
        try require(latestApproval.state == approval.state && latestApproval.body == approval.body
            && latestApproval.user.id == approval.user.id && latestApproval.commit_id == approval.commit_id
            && latestApproval.author_association == approval.author_association
            && latestApproval.submitted_at == approval.submitted_at,
            "Independent approval changed during verification")
        let lastDigest = try hash(artifact, max: 16 * 1024 * 1024)
        try require(lastDigest == sealed, "The sealed review changed during verification")
        try require(approvalData.expires_at.timeIntervalSinceNow > hostGuardLifetime,
            "Independent approval cannot cover the host guard lifetime")
        return reviewed
    }
}

#if !W4_PREFLIGHT
private final class Socket {
    let file: FileHandle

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
    return URL(fileURLWithPath: String(cString: buffer)).resolvingSymlinksInPath()
}

@main
private struct Main {
    static func main() {
        do {
            try require(CommandLine.arguments.count == 1, "The release helper takes no arguments")
            let executable = try executableURL()
            guard let compiledSettings = Data(base64Encoded: reviewSettingsBase64) else {
                throw Hold("Invalid signed release configuration")
            }
            let settings = try decoder.decode(Settings.self, from: compiledSettings)
            let verifier = try Verifier(settings: settings, executable: executable)
            #if W4_PREFLIGHT
            let review = try verifier.verify(executable: executable)
            let result = try JSONEncoder().encode(review)
            try FileHandle.standardOutput.write(contentsOf: result + Data([10]))
            #else
            guard let expected = settings.review else { throw Hold("Missing signed review identity") }
            let socket = try Socket(home: verifier.home)
            try socket.write(Data(#"{"w4_review":{"op":"guard"}}"#.utf8))
            var activated = false
            while true {
                let challenge = try socket.read(Challenge.self)
                try require(challenge.op == "challenge" && challenge.nonce.count == 32
                    && challenge.review == expected, "Host challenge does not name this signed candidate")
                let review = try verifier.verify(executable: executable)
                try require(review == expected, "Live review does not name this signed candidate")
                try socket.write(JSONEncoder().encode(Verified(nonce: challenge.nonce, review: review)))
                let status = try socket.read(Status.self)
                try require(status.op == "active", "Installed host denied review authorization")
                print(activated ? "W4 review guard refreshed" : "W4 review guard activated")
                fflush(stdout)
                activated = true
                Thread.sleep(forTimeInterval: 2)
                try socket.write(Data(#"{"op":"refresh"}"#.utf8))
            }
            #endif
        } catch {
            let reason = (error as? Hold)?.reason ?? "Required release or installed review data unavailable"
            FileHandle.standardError.write(Data("W4 review HOLD (\(reason))\n".utf8))
            exit(2)
        }
    }
}
