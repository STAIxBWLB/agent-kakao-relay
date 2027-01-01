import Darwin
import Foundation

/// The save panel reports only the final directory component. All checks
/// use the configured directory itself and never follow a link or search.
public final class ExportFolder {
    public enum Failure: Error { case invalid, occupied, missing, unexpected }

    public struct File: Equatable {
        public let device: UInt64
        public let inode: UInt64
        public let size: Int64
        private let seconds: Int
        private let nanos: Int

        fileprivate init(_ info: stat) {
            device = UInt64(bitPattern: Int64(info.st_dev))
            inode = info.st_ino
            size = info.st_size
            seconds = info.st_mtimespec.tv_sec
            nanos = info.st_mtimespec.tv_nsec
        }
    }

    private let path: String
    private let directory: stat

    public init(path: String) throws {
        let (fd, info) = try Self.openDirectory(path)
        close(fd)
        self.path = path
        directory = info
    }

    private static func openDirectory(_ path: String) throws -> (Int32, stat) {
        let flags = O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC
        let parts = path.split(separator: "/")
        guard path.hasPrefix("/"), !parts.isEmpty, !parts.contains("."), !parts.contains("..")
        else { throw Failure.invalid }
        var fd = open("/", flags)
        guard fd >= 0 else { throw Failure.invalid }
        for part in parts {
            let next = openat(fd, String(part), flags)
            close(fd)
            guard next >= 0 else { throw Failure.invalid }
            fd = next
        }
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_uid == geteuid(), info.st_mode & 0o7777 == 0o700
        else {
            close(fd)
            throw Failure.invalid
        }
        return (fd, info)
    }

    private func snapshot(_ filename: String) throws -> (names: Set<String>, target: stat?) {
        guard !filename.isEmpty, !filename.utf8.contains(UInt8(ascii: "/")), !filename.utf8.contains(0),
            filename != ".", filename != ".."
        else { throw Failure.invalid }
        let (fd, info) = try Self.openDirectory(path)
        guard info.st_dev == directory.st_dev, info.st_ino == directory.st_ino,
            let stream = fdopendir(fd)
        else {
            close(fd)
            throw Failure.invalid
        }
        defer { closedir(stream) }
        var names = Set<String>()
        while true {
            errno = 0
            guard let entry = readdir(stream) else {
                guard errno == 0 else { throw Failure.invalid }
                break
            }
            let capacity = Int(entry.pointee.d_namlen) + 1
            let name = withUnsafePointer(to: &entry.pointee.d_name) {
                $0.withMemoryRebound(to: CChar.self, capacity: capacity) { String(validatingUTF8: $0) }
            }
            guard let name, names.insert(name).inserted else { throw Failure.invalid }
        }
        var target = stat()
        if fstatat(fd, filename, &target, AT_SYMLINK_NOFOLLOW) == 0 { return (names, target) }
        guard errno == ENOENT else { throw Failure.invalid }
        return (names, nil)
    }

    public func beforeSaving(_ filename: String) throws -> Set<String> {
        let prior = try snapshot(filename)
        guard prior.target == nil, !prior.names.contains(filename) else { throw Failure.occupied }
        return prior.names
    }

    public func saved(_ filename: String, after prior: Set<String>) throws -> File {
        let now = try snapshot(filename)
        guard let info = now.target, now.names.contains(filename) else { throw Failure.missing }
        guard now.names.subtracting(prior) == [filename], info.st_mode & S_IFMT == S_IFREG,
            info.st_nlink == 1, info.st_uid == geteuid(), info.st_size > 0
        else { throw Failure.unexpected }
        return File(info)
    }
}
