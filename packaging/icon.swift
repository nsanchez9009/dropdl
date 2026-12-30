// Draws the app icon: swift packaging/icon.swift out.png
import AppKit
let s = 1024.0
let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 1024, pixelsHigh: 1024, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
let box = NSBezierPath(roundedRect: NSRect(x: 100, y: 100, width: s - 200, height: s - 200), xRadius: 185, yRadius: 185)
NSGradient(starting: NSColor(red: 0.16, green: 0.17, blue: 0.22, alpha: 1), ending: NSColor(red: 0.35, green: 0.38, blue: 0.5, alpha: 1))!.draw(in: box, angle: 90)
NSColor.white.setStroke()
let p = NSBezierPath()
p.lineWidth = 72; p.lineCapStyle = .round; p.lineJoinStyle = .round
p.move(to: NSPoint(x: 512, y: 740)); p.line(to: NSPoint(x: 512, y: 420))
p.move(to: NSPoint(x: 380, y: 545)); p.line(to: NSPoint(x: 512, y: 410)); p.line(to: NSPoint(x: 644, y: 545))
p.move(to: NSPoint(x: 340, y: 290)); p.line(to: NSPoint(x: 684, y: 290))
p.stroke()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
