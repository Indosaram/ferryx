import Foundation

private func expect<T: Equatable>(_ actual: T, _ expected: T, _ name: String) {
    if actual != expected {
        print("FAIL \(name): expected \(expected), got \(actual)")
        exit(1)
    }
}

@main
private enum ShareFilesTest {
    static func main() throws {
        expect(ShareFiles.sanitizeFilename("../a b.pdf"), "a_b.pdf", "path and space")
        expect(ShareFiles.sanitizeFilename("..."), "shared.bin", "nothing left")
        expect(ShareFiles.sanitizeFilename(String(repeating: "a", count: 200) + ".pdf").count, 128, "long name")

        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let inbox = root.appendingPathComponent("inbox")
        try FileManager.default.createDirectory(at: inbox, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let source = root.appendingPathComponent("report.pdf")
        try Data("12345".utf8).write(to: source)
        expect(try ShareFiles.copy(source, into: inbox), "report.pdf", "first copy")
        expect(try ShareFiles.copy(source, into: inbox), "2-report.pdf", "same name keeps both")
        expect(ShareFiles.freeURL("manifest.json", in: inbox).lastPathComponent, "2-manifest.json", "the manifest name is reserved")

        let cut = try ShareFiles.copy(source, into: inbox, limit: 3)
        expect(try Data(contentsOf: inbox.appendingPathComponent(cut)).count, 4, "one byte past the limit")
        print("share_files_test passed")
    }
}
