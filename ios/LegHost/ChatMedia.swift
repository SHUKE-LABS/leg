import AVFoundation
import Darwin
import ImageIO
import QuickLook
import SwiftUI

/// A bridge answer has no capability field. Only workspace exports and
/// imports return a managed name together with a media or content type.
struct ChatMedia: Hashable {
    let copyID: String
    let name: String
    let video: Bool

    init?(_ response: BridgeJSON) {
        guard response["version"] == .number(1), response["status"] == .string("ok"),
              let result = response["result"],
              let id = result["copy_id"]?.stringValue, BridgeValidation.isGeneratedID(id),
              let relative = result["relative_path"]?.stringValue,
              let filename = BridgeValidation.managedName(relativePath: relative, copyID: id),
              let reported = result["name"]?.stringValue, filename.utf8.elementsEqual(reported.utf8)
        else { return nil }
        copyID = id
        name = filename
        if result["media_type"] == .string("video") {
            video = true
        } else {
            guard let mime = result["content_type"]?.stringValue,
                  mime.hasPrefix("image/") || mime.hasPrefix("video/") else { return nil }
            video = mime.hasPrefix("video/")
        }
    }

    func snapshot(root: URL) throws -> ChatMediaSnapshot {
        try BridgeFileSystem.withManagedCopy(managedRoot: root, copyID: copyID, name: name) { source in
            guard source.size <= BridgeLimits.maxTransferBytes else { throw CocoaError(.fileReadTooLarge) }
            return try ChatMediaSnapshot(source: source.descriptor, name: name)
        }
    }
}

/// Quick Look and AVFoundation reopen URLs. Give them a private file
/// created from the checked descriptor, never a path the guest can change.
final class ChatMediaSnapshot {
    static let directory: URL = {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent("chat-media", isDirectory: true)
        try? FileManager.default.removeItem(at: folder)
        return folder
    }()

    let url: URL

    fileprivate init(source: Int32, name: String) throws {
        let folder = Self.directory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        url = folder.appendingPathComponent(name)
        do {
            let parent = open(folder.path, O_RDONLY | O_DIRECTORY)
            guard parent >= 0 else { throw CocoaError(.fileWriteUnknown) }
            defer { close(parent) }
            if fclonefileat(source, parent, name, 0) != 0 {
                let target = openat(parent, name, O_WRONLY | O_CREAT | O_EXCL, mode_t(0o600))
                guard target >= 0 else { throw CocoaError(.fileWriteUnknown) }
                defer { close(target) }
                _ = try BridgeFileSystem.digest(of: source, flag: nil, copyingTo: target)
            }
        } catch {
            try? FileManager.default.removeItem(at: folder)
            throw error
        }
    }

    deinit { try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
}

private struct MediaThumbnail {
    let image: CGImage
    let duration: String?

    static func read(_ url: URL, video: Bool) async throws -> MediaThumbnail? {
        if video {
            let asset = AVURLAsset(url: url)
            let seconds = try await asset.load(.duration).seconds
            guard seconds.isFinite, seconds >= 0, seconds < Double(Int32.max) else { return nil }
            let generator = AVAssetImageGenerator(asset: asset)
            generator.appliesPreferredTrackTransform = true
            generator.maximumSize = CGSize(width: 640, height: 640)
            let frame = try await generator.image(at: .zero)
            let length = Int(seconds.rounded())
            return MediaThumbnail(image: frame.image, duration: String(format: "%d:%02d", length / 60, length % 60))
        }
        let options: [CFString: Any] = [kCGImageSourceCreateThumbnailFromImageAlways: true,
                                        kCGImageSourceCreateThumbnailWithTransform: true,
                                        kCGImageSourceThumbnailMaxPixelSize: 640]
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
              let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else { return nil }
        return MediaThumbnail(image: image, duration: nil)
    }
}

struct ChatMediaCard: View {
    let media: ChatMedia
    let root: URL
    @State private var thumbnail: MediaThumbnail?
    @State private var failure: String?
    @State private var preview: ChatMediaSnapshot?
    @State private var opening = false

    var body: some View {
        VStack(alignment: .leading) {
            if let failure {
                Text(verbatim: failure)
                    .foregroundStyle(ChatColor.muted)
                    .accessibilityIdentifier("chat-media-missing")
            } else if let thumbnail {
                Button {
                    opening = true
                    Task {
                        await load(open: true)
                        opening = false
                    }
                } label: {
                    VStack(alignment: .leading) {
                        Image(decorative: thumbnail.image, scale: 1)
                            .resizable().scaledToFit()
                            .frame(maxWidth: 280, maxHeight: 180)
                            .clipShape(RoundedRectangle(cornerRadius: 12))
                        HStack {
                            Image(systemName: media.video ? "play.circle" : "photo")
                            Text(verbatim: media.name).lineLimit(1).truncationMode(.middle)
                            if let duration = thumbnail.duration { Text(verbatim: duration) }
                        }
                        .font(.subheadline)
                    }
                }
                .disabled(opening)
                .accessibilityLabel(media.video ? Text("Video, \(media.name)") : Text("Photo, \(media.name)"))
                .accessibilityValue(Text(verbatim: thumbnail.duration ?? ""))
                .accessibilityIdentifier("chat-media")
                .quickLookPreview(Binding(get: { preview?.url }, set: { if $0 == nil { preview = nil } }))
            }
        }
        .task(id: root) { await load(open: false) }
    }

    @MainActor
    private func load(open: Bool) async {
        let copy: ChatMediaSnapshot
        do {
            copy = try await Task.detached(priority: .userInitiated) { [media, root] in
                try media.snapshot(root: root)
            }.value
        } catch {
            guard !Task.isCancelled else { return }
            failure = (error as? BridgeFailure)?.reason == "invalid_selection"
                ? String(localized: "The copy of \(media.name) is no longer available.")
                : String(localized: "Could not prepare a preview of \(media.name).")
            return
        }
        guard !Task.isCancelled else { return }
        let result = try? await MediaThumbnail.read(copy.url, video: media.video)
        guard !Task.isCancelled else { return }
        failure = nil
        thumbnail = result
        if open, result != nil { preview = copy }
    }
}
