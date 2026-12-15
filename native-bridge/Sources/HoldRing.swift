import AppKit
import QuartzCore

/// Small circular progress ring shown near the cursor while the user is holding the mouse
/// button on a Finder file (hold-to-open). It appears after half a second and fills over the
/// configured hold duration.
final class HoldRingWindow: NSWindow {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

final class HoldRingView: NSView {
    private let trackLayer = CAShapeLayer()
    private let progressLayer = CAShapeLayer()

    override var isOpaque: Bool { false }

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        setup()
    }

    required init?(coder: NSCoder) {
        super.init(coder: coder)
        setup()
    }

    private func setup() {
        wantsLayer = true
        layer?.backgroundColor = NSColor.clear.cgColor
        let radius = min(bounds.width, bounds.height) / 2.0 - 3.0
        let center = CGPoint(x: bounds.midX, y: bounds.midY)
        let path = CGMutablePath()
        path.addArc(center: center, radius: radius, startAngle: .pi / 2, endAngle: .pi / 2 - 2 * .pi, clockwise: false)

        trackLayer.path = path
        trackLayer.fillColor = NSColor.clear.cgColor
        trackLayer.strokeColor = NSColor(white: 1.0, alpha: 0.28).cgColor
        trackLayer.lineWidth = 3.0
        trackLayer.lineCap = .round

        progressLayer.path = path
        progressLayer.fillColor = NSColor.clear.cgColor
        progressLayer.strokeColor = NSColor(srgbRed: 1.0, green: 0.48, blue: 0.10, alpha: 1.0).cgColor
        progressLayer.lineWidth = 3.0
        progressLayer.lineCap = .round
        progressLayer.strokeEnd = 0.0

        layer?.addSublayer(trackLayer)
        layer?.addSublayer(progressLayer)
    }

    override func layout() {
        super.layout()
        let radius = min(bounds.width, bounds.height) / 2.0 - 3.0
        let center = CGPoint(x: bounds.midX, y: bounds.midY)
        let path = CGMutablePath()
        path.addArc(center: center, radius: radius, startAngle: .pi / 2, endAngle: .pi / 2 - 2 * .pi, clockwise: false)
        trackLayer.path = path
        progressLayer.path = path
    }

    func setProgress(_ value: CGFloat) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        progressLayer.strokeEnd = max(0.0, min(1.0, value))
        CATransaction.commit()
    }
}

final class HoldRingController {
    static let shared = HoldRingController()

    private var window: HoldRingWindow?
    private var view: HoldRingView?

    private let size: CGFloat = 30.0

    func show(at point: CGPoint, progress: CGFloat) {
        DispatchQueue.main.async { [weak self] in
            guard let self = self else { return }
            if self.window == nil {
                let win = HoldRingWindow(
                    contentRect: NSRect(x: 0, y: 0, width: self.size, height: self.size),
                    styleMask: [.borderless],
                    backing: .buffered,
                    defer: false
                )
                win.ignoresMouseEvents = true
                win.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle, .stationary]
                win.isOpaque = false
                win.backgroundColor = .clear
                win.hasShadow = false
                win.level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.statusWindow)))
                win.animationBehavior = .none
                win.isReleasedWhenClosed = false
                let v = HoldRingView(frame: NSRect(x: 0, y: 0, width: self.size, height: self.size))
                win.contentView = v
                self.window = win
                self.view = v
            }
            self.window?.setFrameOrigin(CGPoint(x: point.x + 14, y: point.y - self.size - 14))
            self.view?.setProgress(progress)
            self.window?.orderFrontRegardless()
        }
    }

    func hide() {
        DispatchQueue.main.async { [weak self] in
            self?.window?.orderOut(nil)
            self?.view?.setProgress(0)
        }
    }
}
