// Render the Finder background at both 1× and 2× with a 680 × 400 pt canvas.
import AppKit
import ImageIO
import UniformTypeIdentifiers

let canvas = NSSize(width: 680, height: 400)
let ink = NSColor(srgbRed: 0.08, green: 0.17, blue: 0.17, alpha: 1)
let teal = NSColor(srgbRed: 0.13, green: 0.38, blue: 0.34, alpha: 1)

func drawText(_ text: String, y: CGFloat, font: NSFont, color: NSColor) {
  let styled = NSAttributedString(string: text, attributes: [.font: font, .foregroundColor: color])
  styled.draw(at: NSPoint(x: (canvas.width - styled.size().width) / 2, y: y))
}

func background(scale: Int) -> NSBitmapImageRep {
  let image = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: Int(canvas.width) * scale,
    pixelsHigh: Int(canvas.height) * scale,
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB,
    bytesPerRow: 0, bitsPerPixel: 0
  )!
  image.size = canvas
  let context = NSGraphicsContext(bitmapImageRep: image)!
  NSGraphicsContext.saveGraphicsState()
  NSGraphicsContext.current = context
  defer { NSGraphicsContext.restoreGraphicsState() }
  context.cgContext.scaleBy(x: CGFloat(scale), y: CGFloat(scale))

  NSColor.white.setFill()
  NSBezierPath(rect: NSRect(origin: .zero, size: canvas)).fill()

  // Pale green highlights leave the labels legible and fade at the canvas edges.
  for (center, radius, color) in [
    (
      NSPoint(x: 132, y: 344), CGFloat(240),
      NSColor(srgbRed: 0.81, green: 0.93, blue: 0.89, alpha: 1)
    ),
    (
      NSPoint(x: 537, y: 278), CGFloat(240),
      NSColor(srgbRed: 0.86, green: 0.94, blue: 0.95, alpha: 1)
    ),
  ] {
    NSGradient(starting: color, ending: color.withAlphaComponent(0))?.draw(
      fromCenter: center, radius: 0, toCenter: center, radius: radius, options: []
    )
  }

  let transparentWhite = NSColor.white.withAlphaComponent(0)
  NSGradient(starting: transparentWhite, ending: .white)?.draw(
    in: NSRect(x: 0, y: 0, width: canvas.width, height: 70), angle: -90
  )
  NSGradient(starting: transparentWhite, ending: .white)?.draw(
    in: NSRect(x: 620, y: 0, width: 60, height: canvas.height), angle: 0
  )

  drawText("Elite Studio", y: 298, font: .systemFont(ofSize: 35, weight: .semibold), color: ink)
  drawText(
    "Drag Elite Studio to Applications", y: 265,
    font: .systemFont(ofSize: 15, weight: .medium), color: teal)

  let arrow = NSBezierPath()
  arrow.move(to: NSPoint(x: 318, y: 188))
  arrow.line(to: NSPoint(x: 362, y: 188))
  arrow.move(to: NSPoint(x: 349, y: 200))
  arrow.line(to: NSPoint(x: 362, y: 188))
  arrow.line(to: NSPoint(x: 349, y: 176))
  arrow.lineWidth = 3
  arrow.lineCapStyle = .round
  arrow.lineJoinStyle = .round
  teal.setStroke()
  arrow.stroke()
  return image
}

guard CommandLine.arguments.count == 2 else {
  fputs("Usage: installer-background OUTPUT.tiff\n", stderr)
  exit(2)
}
let output = URL(fileURLWithPath: CommandLine.arguments[1])
guard
  let tiff = CGImageDestinationCreateWithURL(
    output as CFURL, UTType.tiff.identifier as CFString, 2, nil
  )
else {
  fputs("Could not open the installer background for writing\n", stderr)
  exit(1)
}
for scale in [1, 2] {
  CGImageDestinationAddImage(
    tiff, background(scale: scale).cgImage!,
    [
      kCGImagePropertyDPIWidth: 72 * scale,
      kCGImagePropertyDPIHeight: 72 * scale,
      kCGImagePropertyTIFFDictionary: [kCGImagePropertyTIFFCompression: 5],  // LZW
    ] as CFDictionary)
}
guard CGImageDestinationFinalize(tiff) else {
  fputs("Could not encode the installer background\n", stderr)
  exit(1)
}
