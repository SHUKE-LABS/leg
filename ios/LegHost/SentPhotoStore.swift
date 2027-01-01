import Foundation

/// What the app keeps of a photo it sent. The guest keeps the photo itself but
/// gives out only its type and its length.
struct SentPhoto: Codable, Equatable {
    let name: String
    let mediaType: String
    let byteLength: UInt64
    /// A small PNG, or nil when the photo could not be drawn.
    let thumbnail: Data?
}

/// The names and the thumbnails of the sent photos, one file for each.
///
/// A record is found by the place of its turn: the session, and the index of
/// the turn before it. The app knows that place before it submits the turn,
/// and a session only grows at its end, so no two photos share one.
struct SentPhotoStore {
    let root: URL

    /// `Application Support/LegHost/sent-photos`.
    static let standard = SentPhotoStore(
        root: FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("LegHost/sent-photos", isDirectory: true))

    /// Writes the record of the turn after `turn`, or removes it for nil.
    func set(_ photo: SentPhoto?, in session: String, after turn: UInt64?) throws {
        let file = try url(in: session, after: turn)
        guard let photo else {
            if FileManager.default.fileExists(atPath: file.path) { try FileManager.default.removeItem(at: file) }
            return
        }
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(),
                                                withIntermediateDirectories: true)
        try JSONEncoder().encode(photo).write(to: file, options: .atomic)
    }

    /// The record of the turn after `turn`, or nil.
    func photo(in session: String, after turn: UInt64?) -> SentPhoto? {
        guard let file = try? url(in: session, after: turn), let data = try? Data(contentsOf: file) else { return nil }
        return try? JSONDecoder().decode(SentPhoto.self, from: data)
    }

    /// Moves the records of a session whose id changed.
    func move(from old: String, to new: String) throws {
        let files = FileManager.default
        let source = try directory(of: old)
        guard files.fileExists(atPath: source.path) else { return }
        let target = try directory(of: new)
        try files.createDirectory(at: target, withIntermediateDirectories: true)
        for file in try files.contentsOfDirectory(at: source, includingPropertiesForKeys: nil) {
            let place = target.appendingPathComponent(file.lastPathComponent)
            if files.fileExists(atPath: place.path) { try files.removeItem(at: place) }
            try files.moveItem(at: file, to: place)
        }
        try files.removeItem(at: source)
    }

    private func directory(of session: String) throws -> URL {
        guard BridgeValidation.isSafeBasename(session) else { throw CocoaError(.fileWriteInvalidFileName) }
        return root.appendingPathComponent(session, isDirectory: true)
    }

    private func url(in session: String, after turn: UInt64?) throws -> URL {
        try directory(of: session).appendingPathComponent("\(turn.map { "\($0)" } ?? "start").json")
    }
}
