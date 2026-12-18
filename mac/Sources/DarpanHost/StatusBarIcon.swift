import AppKit
import CoreGraphics

/// Minimal monochrome template version of Darpan's lotus-mirror-cursor logo for macOS menu bar items.
public enum StatusBarIcon {
    /// Standard macOS menu bar template icon point size.
    public static let pointSize = NSSize(width: 18, height: 18)

    /// Returns a resolution-independent macOS template `NSImage` that adapts natively
    /// to Light/Dark menu bars and Retina backing scales.
    public static func make(accessibilityDescription: String) -> NSImage {
        let image = NSImage(size: pointSize, flipped: true) { rect in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
            draw(in: ctx, rect: rect)
            return true
        }
        image.isTemplate = true
        image.accessibilityDescription = accessibilityDescription
        return image
    }

    /// Draws the minimal 8-petal lotus + mirror ring + cursor silhouette in flipped coordinates
    /// (origin top-left, +y downward) using opaque ink so macOS template tinting reads the alpha mask.
    public static func draw(in ctx: CGContext, rect: CGRect) {
        let side = min(rect.width, rect.height)
        guard side > 0 else { return }

        ctx.saveGState()
        defer { ctx.restoreGState() }

        ctx.translateBy(x: rect.midX, y: rect.midY)
        let scale = side / 18.0
        ctx.scaleBy(x: scale, y: scale)

        let ink = CGColor(gray: 0.0, alpha: 1.0)
        ctx.setFillColor(ink)
        ctx.setStrokeColor(ink)

        // 8 simplified lotus petals radiating around the mirror bezel with crisp breathing gaps.
        for k in 0..<8 {
            ctx.saveGState()
            ctx.rotate(by: CGFloat(k) * (.pi / 4.0))
            ctx.beginPath()
            ctx.move(to: CGPoint(x: 0.0, y: -5.85))
            ctx.addCurve(
                to: CGPoint(x: 0.0, y: -8.92),
                control1: CGPoint(x: 1.42, y: -6.40),
                control2: CGPoint(x: 1.65, y: -7.75)
            )
            ctx.addCurve(
                to: CGPoint(x: 0.0, y: -5.85),
                control1: CGPoint(x: -1.65, y: -7.75),
                control2: CGPoint(x: -1.42, y: -6.40)
            )
            ctx.closePath()
            ctx.fillPath()
            ctx.restoreGState()
        }

        // Circular mirror ring (outer r=5.40, inner r=4.20).
        ctx.setLineWidth(1.20)
        ctx.beginPath()
        ctx.addArc(center: .zero, radius: 4.80, startAngle: 0, endAngle: .pi * 2.0, clockwise: false)
        ctx.strokePath()

        // Darpan pointer cursor centered inside the mirror (matching logo.svg geometry).
        let sc: CGFloat = 0.205
        let ox: CGFloat = 0.08
        let oy: CGFloat = 0.12
        let cursor: [(CGFloat, CGFloat)] = [
            (-9.0, -17.0),
            (-9.0, 11.0),
            (-2.5, 4.5),
            (2.0, 14.5),
            (6.5, 12.5),
            (2.0, 2.5),
            (11.0, 2.5),
        ]
        ctx.beginPath()
        ctx.move(to: CGPoint(x: cursor[0].0 * sc + ox, y: cursor[0].1 * sc + oy))
        for pt in cursor.dropFirst() {
            ctx.addLine(to: CGPoint(x: pt.0 * sc + ox, y: pt.1 * sc + oy))
        }
        ctx.closePath()
        ctx.fillPath()
    }
}
