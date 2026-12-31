import AppKit
import AVFoundation
import CoreGraphics
import ImageIO
import QuartzCore
import UniformTypeIdentifiers
import Vision

/// Apple Silicon native media preview & thumbnail acceleration engine:
/// - In-process ImageIO hardware decode (bypasses `ThumbnailsAgent` XPC for still images)
/// - Adaptive per-volume decode concurrency via `volumeThumbnailBudget` (SSD=8, Network/USB=2, HDD=1)
/// - XNU `VM_PURGABLE_VOLATILE` L2 thumbnail cache (`PurgeableByteCache`)
/// - Hardware VideoToolbox / AVFoundation video thumbnails with dark-frame skipping
/// - Hover filmstrip keyframe scrubbing on SSD video tiles
/// - Progressive 2-stage EDR/HDR image preview (`CALayer.wantsExtendedDynamicRangeContent`)
/// - Offline Apple Vision / ANE text recognition (`VNRecognizeTextRequest`)
enum MediaPreviewEngine {
    /// Still image extensions handled directly in-process via ImageIO.
    static let imageExtensions: Set<String> = [
        "jpg", "jpeg", "jpe", "heic", "heif", "hif", "png", "webp", "tif", "tiff",
        "gif", "bmp", "avif", "jxl", "dng", "cr2", "cr3", "nef", "arw", "raf",
        "orf", "rw2", "pef", "srw", "psd", "jp2", "icns",
    ]

    /// Video extensions handled directly via AVFoundation / VideoToolbox.
    static let videoExtensions: Set<String> = [
        "mp4", "mov", "m4v", "mkv", "webm", "avi", "ts", "m2ts", "mts", "mpg", "mpeg",
    ]

    static func isImage(_ path: String) -> Bool {
        let ext = (path as NSString).pathExtension.lowercased()
        return !ext.isEmpty && imageExtensions.contains(ext)
    }

    static func isVideo(_ path: String) -> Bool {
        let ext = (path as NSString).pathExtension.lowercased()
        return !ext.isEmpty && videoExtensions.contains(ext)
    }

    /// 64 MiB XNU `VM_PURGABLE_VOLATILE` L2 cache for JPEG-compressed thumbnails.
    /// Reclaimed automatically by the kernel under memory pressure without evicting hot UI state.
    static let purgeableThumbCache = PurgeableByteCache(maxBytes: 64 * 1024 * 1024)

    /// In-memory cache of hover filmstrips for video tiles (`key -> [NSImage]`).
    private static let filmstripCache: NSCache<NSString, NSArray> = {
        let c = NSCache<NSString, NSArray>()
        c.countLimit = 48
        return c
    }()

    /// Bounded concurrency gates matched to `VolumeThumbnailBudget.maxConcurrentDecodes`.
    private static let ssdGate = DispatchSemaphore(value: 8)
    private static let slowGate = DispatchSemaphore(value: 2)
    private static let hddGate = DispatchSemaphore(value: 1)
    private static let decodeQueue = DispatchQueue(
        label: "com.rustyfiles.media-decode",
        qos: .userInitiated,
        attributes: .concurrent
    )

    private static func gate(for budget: VolumeThumbnailBudget) -> DispatchSemaphore {
        if budget.maxConcurrentDecodes <= 1 { return hddGate }
        if budget.maxConcurrentDecodes <= 2 { return slowGate }
        return ssdGate
    }

    /// Called from `AppDelegate` on XNU memory-pressure notifications.
    static func handleMemoryPressure(level: UInt8) {
        if level >= 2 {
            _ = purgeableThumbCache.clear()
            filmstripCache.removeAllObjects()
        } else {
            _ = purgeableThumbCache.demoteCold()
        }
    }

    static func clearCaches() {
        _ = purgeableThumbCache.clear()
        filmstripCache.removeAllObjects()
    }

    // MARK: - L2 Purgeable Thumbnail Codec

    static func cachedPurgeableThumbnail(forKey key: String) -> CGImage? {
        guard let data = purgeableThumbCache.get(key: key) else { return nil }
        guard let src = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
        return CGImageSourceCreateImageAtIndex(src, 0, [kCGImageSourceShouldCacheImmediately: true] as CFDictionary)
    }

    static func storePurgeableThumbnail(_ cg: CGImage, forKey key: String) {
        guard let data = encodeJPEG(cg, quality: 0.82) else { return }
        _ = purgeableThumbCache.store(key: key, data: data)
    }

    private static func encodeJPEG(_ cg: CGImage, quality: CGFloat) -> Data? {
        let out = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(out, UTType.jpeg.identifier as CFString, 1, nil) else {
            return nil
        }
        let opts: [CFString: Any] = [kCGImageDestinationLossyCompressionQuality: quality]
        CGImageDestinationAddImage(dest, cg, opts as CFDictionary)
        guard CGImageDestinationFinalize(dest) else { return nil }
        return out as Data
    }

    // MARK: - Fast In-Process Thumbnail Decode (ImageIO + VideoToolbox)

    /// Attempts fast in-process thumbnail generation (ImageIO for images, AVFoundation/VideoToolbox
    /// for video with dark-frame skip), bounded by the volume's adaptive I/O budget.
    /// Calls `completion(nil)` when the format should fall back to `QLThumbnailGenerator`.
    static func decodeThumbnailFast(
        path: String,
        cacheKey: String,
        maxPixelSize: Int,
        completion: @escaping @Sendable (CGImage?) -> Void
    ) {
        // Never open cloud-only dataless files (would trigger FileProvider download).
        if FileListController.isOnlineOnly(path) {
            completion(nil)
            return
        }
        let img = isImage(path)
        let vid = !img && isVideo(path)
        guard img || vid else {
            completion(nil)
            return
        }

        decodeQueue.async {
            if let hit = cachedPurgeableThumbnail(forKey: cacheKey) {
                completion(hit)
                return
            }

            let budget = volumeThumbnailBudget(path: path)
            let sem = gate(for: budget)
            sem.wait()

            if img {
                defer { sem.signal() }
                let cg = decodeImageThumbnailSync(
                    path: path,
                    maxPixelSize: maxPixelSize,
                    preferEmbeddedFirst: budget.preferEmbeddedOnly
                )
                if let cg { storePurgeableThumbnail(cg, forKey: cacheKey) }
                completion(cg)
            } else {
                Task.detached(priority: .userInitiated) {
                    defer { sem.signal() }
                    let cg = await decodeVideoThumbnailAsync(path: path, maxPixelSize: maxPixelSize)
                    if let cg { storePurgeableThumbnail(cg, forKey: cacheKey) }
                    completion(cg)
                }
            }
        }
    }

    /// Synchronous ImageIO thumbnail decode with optional embedded-EXIF fast path.
    static func decodeImageThumbnailSync(
        path: String,
        maxPixelSize: Int,
        preferEmbeddedFirst: Bool
    ) -> CGImage? {
        let url = URL(fileURLWithPath: path)
        guard let src = CGImageSourceCreateWithURL(url as CFURL, [kCGImageSourceShouldCache: false] as CFDictionary) else {
            return nil
        }
        let px = max(32, maxPixelSize)
        if preferEmbeddedFirst {
            let embeddedOpts: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageIfAbsent: false,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceShouldCacheImmediately: true,
                kCGImageSourceThumbnailMaxPixelSize: px,
            ]
            if let cg = CGImageSourceCreateThumbnailAtIndex(src, 0, embeddedOpts as CFDictionary) {
                return cg
            }
        }
        let opts: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: px,
        ]
        return CGImageSourceCreateThumbnailAtIndex(src, 0, opts as CFDictionary)
    }

    /// Hardware VideoToolbox / AVFoundation video thumbnail that skips pure-black intro frames.
    private static func decodeVideoThumbnailAsync(path: String, maxPixelSize: Int) async -> CGImage? {
        let asset = AVURLAsset(url: URL(fileURLWithPath: path))
        guard let dur = try? await asset.load(.duration), dur.isNumeric, dur.seconds > 0 else {
            return nil
        }
        let seconds = dur.seconds
        let gen = AVAssetImageGenerator(asset: asset)
        gen.appliesPreferredTrackTransform = true
        gen.maximumSize = CGSize(width: maxPixelSize, height: maxPixelSize)
        let tol = CMTime(seconds: 0.5, preferredTimescale: 600)
        gen.requestedTimeToleranceBefore = tol
        gen.requestedTimeToleranceAfter = tol

        let candidates: [Double] = seconds < 2.0
            ? [seconds * 0.25, seconds * 0.5]
            : [min(1.5, seconds * 0.12), seconds * 0.25, seconds * 0.5]

        var fallback: CGImage?
        for t in candidates {
            let cm = CMTime(seconds: t, preferredTimescale: 600)
            if let cg = try? await gen.image(at: cm).image {
                if !isMostlyDark(cg) { return cg }
                if fallback == nil { fallback = cg }
            }
        }
        return fallback
    }

    /// Fast 8x8 grayscale luma probe to detect fade-from-black video frames.
    private static func isMostlyDark(_ cg: CGImage) -> Bool {
        var pixels = [UInt8](repeating: 0, count: 64)
        guard let ctx = CGContext(
            data: &pixels,
            width: 8,
            height: 8,
            bitsPerComponent: 8,
            bytesPerRow: 8,
            space: CGColorSpaceCreateDeviceGray(),
            bitmapInfo: CGImageAlphaInfo.none.rawValue
        ) else {
            return false
        }
        ctx.interpolationQuality = .low
        ctx.draw(cg, in: CGRect(x: 0, y: 0, width: 8, height: 8))
        let sum = pixels.reduce(0) { $0 + Int($1) }
        return (sum / 64) < 14
    }

    // MARK: - Video Hover Filmstrip Scrubbing (SSD Only)

    /// Extracts evenly spaced keyframes for hover scrubbing on video tiles.
    /// Automatically disabled on rotational HDDs, network shares, and slow removable flash.
    static func requestVideoFilmstrip(
        path: String,
        cacheKey: String,
        scale: CGFloat,
        maxPixelSize: Int,
        count: Int = 6,
        completion: @escaping @Sendable ([NSImage]?) -> Void
    ) {
        if let cached = filmstripCache.object(forKey: cacheKey as NSString) as? [NSImage] {
            completion(cached)
            return
        }
        if FileListController.isOnlineOnly(path) {
            completion(nil)
            return
        }
        Task.detached(priority: .utility) {
            let budget = volumeThumbnailBudget(path: path)
            guard budget.allowVideoScrub else {
                completion(nil)
                return
            }
            let asset = AVURLAsset(url: URL(fileURLWithPath: path))
            guard let dur = try? await asset.load(.duration), dur.isNumeric, dur.seconds >= 1.0 else {
                completion(nil)
                return
            }
            let gen = AVAssetImageGenerator(asset: asset)
            gen.appliesPreferredTrackTransform = true
            gen.maximumSize = CGSize(width: maxPixelSize, height: maxPixelSize)
            let tol = CMTime(seconds: 0.75, preferredTimescale: 600)
            gen.requestedTimeToleranceBefore = tol
            gen.requestedTimeToleranceAfter = tol

            let total = dur.seconds
            let fractions = (0..<count).map { i in 0.10 + (0.80 * Double(i) / Double(max(count - 1, 1))) }
            var frames: [NSImage] = []
            frames.reserveCapacity(count)
            for frac in fractions {
                let cm = CMTime(seconds: total * frac, preferredTimescale: 600)
                if let cg = try? await gen.image(at: cm).image {
                    let img = NSImage(
                        cgImage: cg,
                        size: NSSize(width: CGFloat(cg.width) / scale, height: CGFloat(cg.height) / scale)
                    )
                    frames.append(img)
                }
            }
            guard frames.count >= 2 else {
                completion(nil)
                return
            }
            filmstripCache.setObject(frames as NSArray, forKey: cacheKey as NSString)
            completion(frames)
        }
    }

    // MARK: - Progressive EDR / HDR Image Decoding

    /// Decodes a still image for `PreviewPane` / `GalleryStageView`, requesting HDR/EDR decoding
    /// when `preferHDR` is true so 10-bit HEIC / Gain Map photos light up XDR displays natively.
    static func decodePreviewImage(
        url: URL,
        maxPixelSize: Int,
        preferHDR: Bool
    ) -> CGImage? {
        guard let src = CGImageSourceCreateWithURL(url as CFURL, [kCGImageSourceShouldCache: false] as CFDictionary) else {
            return nil
        }
        var opts: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: max(128, maxPixelSize),
        ]
        if preferHDR {
            opts[kCGImageSourceDecodeRequest] = kCGImageSourceDecodeToHDR
        }
        if let cg = CGImageSourceCreateThumbnailAtIndex(src, 0, opts as CFDictionary) {
            return cg
        }
        if preferHDR {
            opts.removeValue(forKey: kCGImageSourceDecodeRequest)
            return CGImageSourceCreateThumbnailAtIndex(src, 0, opts as CFDictionary)
        }
        return nil
    }

    /// Formats color profile, bit depth, and HDR status from `CGImageSourceCopyPropertiesAtIndex`.
    static func imageColorSummary(props: [CFString: Any], source: CGImageSource) -> String? {
        var parts: [String] = []
        if let profile = props[kCGImagePropertyProfileName] as? String, !profile.isEmpty {
            parts.append(profile)
        } else if let model = props[kCGImagePropertyColorModel] as? String, !model.isEmpty {
            parts.append(model)
        }
        if let depth = props[kCGImagePropertyDepth] as? Int, depth > 0 {
            parts.append("\(depth)-bit")
        }
        let hasGainMap = CGImageSourceCopyAuxiliaryDataInfoAtIndex(
            source, 0, kCGImageAuxiliaryDataTypeHDRGainMap
        ) != nil
        let isHighBit = (props[kCGImagePropertyDepth] as? Int ?? 8) > 8
        if hasGainMap || isHighBit {
            parts.append("HDR")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    // MARK: - Offline Apple Vision / ANE OCR

    /// Runs offline `VNRecognizeTextRequest` on ANE for `url`, cached in `PreviewPane.blobCache`
    /// (`VM_PURGABLE_VOLATILE`) so revisiting an image never re-runs OCR.
    static func recognizeImageText(url: URL, cacheKey: String) -> String? {
        let key = "ocr:\(cacheKey)"
        if let cached = PreviewPane.blobCache.get(key: key) {
            let text = String(data: cached, encoding: .utf8) ?? ""
            return text.isEmpty ? nil : text
        }
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.recognitionLanguages = ["zh-Hant", "zh-Hans", "en-US"]
        request.usesLanguageCorrection = true

        let handler = VNImageRequestHandler(url: url, options: [:])
        do {
            try handler.perform([request])
        } catch {
            return nil
        }
        let lines = (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }
        let joined = lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        _ = PreviewPane.blobCache.store(key: key, data: Data(joined.utf8))
        if !joined.isEmpty {
            _ = ocrIndexUpsert(path: url.path, text: joined)
        }
        return joined.isEmpty ? nil : joined
    }
}

/// Hardware-backed `NSView` that presents a `CGImage` directly on a `CALayer` with
/// `wantsExtendedDynamicRangeContent = true` so HDR / Gain Map images render natively on XDR displays.
@MainActor
final class EDRImageView: NSView {
    private let imageLayer = CALayer()

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.masksToBounds = true
        imageLayer.contentsGravity = .resizeAspect
        imageLayer.wantsExtendedDynamicRangeContent = true
        layer?.addSublayer(imageLayer)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    var cgImage: CGImage? {
        didSet {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            imageLayer.contents = cgImage
            CATransaction.commit()
        }
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        imageLayer.frame = bounds
        CATransaction.commit()
    }
}
