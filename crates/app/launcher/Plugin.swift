import AppKit
import ImageIO

private struct Frames {
    static let maxPixels = 256
    static let minPixels = 64
    /// 展開したコマの合計の上限。コマは Dock の補助プロセスの中に持つので、長い GIF でメモリを食い尽くさないようにする
    static let budgetBytes = 64 * 1024 * 1024
    var images: [NSImage] = []
    var delays: [TimeInterval] = []

    init?(url: URL) {
        guard let src = CGImageSourceCreateWithURL(url as CFURL, nil) else { return nil }
        let count = CGImageSourceGetCount(src)
        guard count > 0 else { return nil }
        // タイルの最大表示(拡大時 128pt の 2 倍)を超える分は縮める。コマ数が多くて上限を超えるなら、さらに縮め、
        // それでも足りなければコマを間引く(間引いたコマの表示時間は前のコマに足して、全体の速さを保つ)
        let fit = Int((Double(Frames.budgetBytes) / Double(4 * count)).squareRoot())
        let side = min(Frames.maxPixels, max(Frames.minPixels, fit))
        let stride = max(1, Int((Double(4 * count * side * side) / Double(Frames.budgetBytes)).rounded(.up)))
        let thumb: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: side,
        ]
        var lastPixels: Data?
        var firstPixels: Data?
        for i in 0..<count {
            let props = CGImageSourceCopyPropertiesAtIndex(src, i, nil) as? [CFString: Any]
            let gif = props?[kCGImagePropertyGIFDictionary] as? [CFString: Any]
            let d = (gif?[kCGImagePropertyGIFUnclampedDelayTime] as? Double)
                ?? (gif?[kCGImagePropertyGIFDelayTime] as? Double) ?? 0.1
            // 0 や極端に短い値はブラウザと同じく 0.1 秒に寄せる。Dock の描き直しを詰まらせないため
            let delay = d < 0.02 ? 0.1 : d
            if i % stride != 0 {
                if !delays.isEmpty { delays[delays.count - 1] += delay }
                continue
            }
            let width = (props?[kCGImagePropertyPixelWidth] as? Int) ?? 0
            let height = (props?[kCGImagePropertyPixelHeight] as? Int) ?? 0
            // 大きいコマは元の大きさで展開せず、縮小版を直接作る
            let cg = max(width, height) > side
                ? CGImageSourceCreateThumbnailAtIndex(src, i, thumb as CFDictionary)
                : CGImageSourceCreateImageAtIndex(src, i, nil)
            guard let cg else { continue }
            // 前のコマと同じ絵なら表示時間だけ足す。Dock は display() のたびに縮小版を作り直すので、描き直す回数がそのまま負荷になる
            let pixels = Frames.pixels(cg)
            if let pixels, pixels == lastPixels, !delays.isEmpty {
                delays[delays.count - 1] += delay
                continue
            }
            if images.isEmpty { firstPixels = pixels }
            lastPixels = pixels
            images.append(NSImage(cgImage: cg, size: NSSize(width: cg.width, height: cg.height)))
            delays.append(delay)
        }
        if images.isEmpty { return nil }
        // 最後のコマが最初と同じなら、周回の継ぎ目で同じ絵を描き直すことになるので最初のコマにまとめる
        if images.count > 1, let lastPixels, lastPixels == firstPixels {
            delays[0] += delays.removeLast()
            images.removeLast()
        }
        // 1 コマだけなら描き直す必要がない。差し替えの検知のためにゆっくり回す
        if images.count == 1 { delays = [2] }
    }

    /// 形式の違うコマは別物として扱う(まとめないだけで、見た目は変わらない)
    private static func pixels(_ cg: CGImage) -> Data? {
        guard let data = cg.dataProvider?.data else { return nil }
        var key = Data("\(cg.width)x\(cg.height) \(cg.bytesPerRow) \(cg.bitsPerPixel) \(cg.bitmapInfo.rawValue) \(cg.alphaInfo.rawValue)".utf8)
        key.append(data as Data)
        return key
    }
}

/// コマを Dock のスナップショットと同じ画素形式・大きさに変換しておいて描くビュー。
/// Dock はタイルを RGBAf16 のビットマップに描かせるので、8bit のコマのままだと毎コマ変換と縮小が走る(sample で確認)。
/// 変換済みのコマを描くと補助プロセスの CPU が約 35% 減った(同時に並べた A/B、入れ替えても同じ傾向)
final class FrameView: NSView {
    /// 変換済みのコマの合計の上限。超える長い GIF は変換せず、元のコマをそのまま描く(従来どおり)
    static let budgetBytes = 32 * 1024 * 1024
    var images: [NSImage] = [] { didSet { converted = [:]; key = nil } }
    var index = 0
    private var key: String?
    private var converted: [Int: CGImage] = [:]

    override func draw(_ dirtyRect: NSRect) {
        guard index < images.count, let ctx = NSGraphicsContext.current?.cgContext else { return }
        if let cg = convertedFrame(for: ctx) {
            ctx.interpolationQuality = .none
            ctx.draw(cg, in: bounds)
        } else if let cg = images[index].cgImage(forProposedRect: nil, context: nil, hints: nil) {
            ctx.interpolationQuality = .high
            ctx.draw(cg, in: Self.fit(cg, in: bounds))
        }
    }

    private func convertedFrame(for ctx: CGContext) -> CGImage? {
        let device = ctx.convertToDeviceSpace(bounds).integral
        let width = Int(device.width), height = Int(device.height)
        let bpc = ctx.bitsPerComponent, bpp = ctx.bitsPerPixel
        guard width > 0, height > 0, bpc > 0, let space = ctx.colorSpace,
              images.count * width * height * bpp / 8 <= Self.budgetBytes else { return nil }
        let info = ctx.bitmapInfo.rawValue
        // タイルの大きさや Dock の描き先の形式が変わったら作り直す
        let newKey = "\(width)x\(height) \(bpc) \(bpp) \(info) \(space.name.map { $0 as String } ?? "?")"
        if newKey != key {
            key = newKey
            converted = [:]
        }
        if let done = converted[index] { return done }
        guard let target = CGContext(data: nil, width: width, height: height, bitsPerComponent: bpc, bytesPerRow: 0, space: space, bitmapInfo: info),
              let cg = images[index].cgImage(forProposedRect: nil, context: nil, hints: nil) else { return nil }
        target.interpolationQuality = .high
        target.draw(cg, in: Self.fit(cg, in: CGRect(x: 0, y: 0, width: width, height: height)))
        converted[index] = target.makeImage()
        return converted[index]
    }

    /// 縦横比を保って枠の中央に収める
    private static func fit(_ image: CGImage, in rect: CGRect) -> CGRect {
        let scale = min(rect.width / CGFloat(image.width), rect.height / CGFloat(image.height))
        let size = CGSize(width: CGFloat(image.width) * scale, height: CGFloat(image.height) * scale)
        return CGRect(x: rect.midX - size.width / 2, y: rect.midY - size.height / 2, width: size.width, height: size.height)
    }
}

/// Dock がピン留めのタイルのために読み込むプラグイン。画像は起動用アプリの Info.plist の DMTileImage を読む。
/// DockMorph が画像を差し替えたら、次の周回で読み直す(Dock の再起動は要らない)
@objc(DMAnimTilePlugin)
final class DMAnimTilePlugin: NSObject, NSDockTilePlugIn {
    private var tile: NSDockTile?
    private let view = FrameView()
    private var frames: Frames?
    private var index = 0
    private var loadedDate: Date?
    /// Dock のウィンドウを最後に見た時刻と結果。画面のウィンドウ一覧を取るのに 1 回 1ms 近くかかるので、毎コマではなく 1 秒おきに調べる
    private var dockCheckedAt = Date.distantPast
    private var dockVisible = true
    /// Dock が再起動すると補助プロセスごと作り直されるので、pid は一度引けば変わらない
    private lazy var dockPID = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.dock").first?.processIdentifier
    private var generation = 0
    /// 画面に出ていない理由。空でなければコマ送りを止める。Dock はコマごとに display() の結果を複製して縮小版を
    /// 作り直すので(実測)、誰も見ていない間も回し続けると Dock の CPU を使い続ける
    private var hiddenReasons: Set<String> = []
    private var observers: [(NotificationCenter, NSObjectProtocol)] = []

    /// 起動用アプリの Info.plist の DMTileImage(DockMorph のデータの場所)。画像を変えても起動用アプリを署名し直さずに済む
    private lazy var imageURL: URL = {
        let launcher = Bundle(for: DMAnimTilePlugin.self).bundleURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        if let path = Bundle(url: launcher)?.infoDictionary?["DMTileImage"] as? String {
            return URL(fileURLWithPath: path)
        }
        // DMTileImage を書く前に作られた起動用アプリ
        return launcher.appendingPathComponent("Contents/Resources/tile-image")
    }()

    func setDockTile(_ dockTile: NSDockTile?) {
        generation += 1
        tile = dockTile
        guard let dockTile else {
            stopObserving()
            return
        }
        dockTile.contentView = view
        reloadIfChanged()
        if observers.isEmpty { observeVisibility() }
        step(generation)
    }

    private func observeVisibility() {
        let workspace = NSWorkspace.shared.notificationCenter
        let distributed = DistributedNotificationCenter.default()
        let pairs: [(NotificationCenter, Notification.Name, String, Bool)] = [
            (workspace, NSWorkspace.screensDidSleepNotification, "sleep", true),
            (workspace, NSWorkspace.screensDidWakeNotification, "sleep", false),
            // ファストユーザスイッチで別のユーザーに切り替わっている間
            (workspace, NSWorkspace.sessionDidResignActiveNotification, "session", true),
            (workspace, NSWorkspace.sessionDidBecomeActiveNotification, "session", false),
            (distributed, Notification.Name("com.apple.screenIsLocked"), "lock", true),
            (distributed, Notification.Name("com.apple.screenIsUnlocked"), "lock", false),
        ]
        observers = pairs.map { center, name, reason, hidden in
            (center, center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                self?.setHidden(reason, hidden)
            })
        }
    }

    private func stopObserving() {
        for (center, token) in observers { center.removeObserver(token) }
        observers = []
        hiddenReasons = []
    }

    private func setHidden(_ reason: String, _ hidden: Bool) {
        let wasHidden = !hiddenReasons.isEmpty
        if hidden { hiddenReasons.insert(reason) } else { hiddenReasons.remove(reason) }
        guard wasHidden != !hiddenReasons.isEmpty else { return }
        // 予約済みの次のコマを無効にする。再開時は止めたコマの続きから回す
        generation += 1
        if hiddenReasons.isEmpty { step(generation) }
    }

    private func reloadIfChanged() {
        let date = (try? FileManager.default.attributesOfItem(atPath: imageURL.path))?[.modificationDate] as? Date
        guard date != loadedDate else { return }
        loadedDate = date
        frames = Frames(url: imageURL)
        index = 0
        view.images = frames?.images ?? []
        if frames == nil { NSLog("DockMorph: cannot read the tile image: \(imageURL.path)") }
    }

    /// フルスクリーンのアプリを使っている間など、Dock のウィンドウが画面に出ていなければ false。
    /// フルスクリーン中にポインタで Dock を出したときも、次の確認(最大 1 秒後)で再開する
    private func isDockOnScreen() -> Bool {
        let now = Date()
        guard now.timeIntervalSince(dockCheckedAt) >= 1 else { return dockVisible }
        dockCheckedAt = now
        guard let dockPID else { return true }
        let windows = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[CFString: Any]] ?? []
        let visible = windows.contains { ($0[kCGWindowOwnerPID] as? Int32) == dockPID }
        if visible != dockVisible { NSLog("DockMorph: Dock window \(visible ? "shown, resuming" : "hidden, pausing") the tile animation") }
        dockVisible = visible
        return visible
    }

    private func step(_ gen: Int) {
        guard gen == generation, hiddenReasons.isEmpty, let tile else { return }
        if index == 0 { reloadIfChanged() }
        guard let frames else {
            // 起動時に画像がまだ読めなくても、後から配置・修復された画像を拾い直す。
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in self?.step(gen) }
            return
        }
        guard isDockOnScreen() else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in self?.step(gen) }
            return
        }
        view.index = index
        tile.display()
        let delay = frames.delays[index]
        index = (index + 1) % frames.images.count
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in self?.step(gen) }
    }
}
