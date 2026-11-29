// Draws the test pattern the way a Quest 3 capture of one eye shows a panel, for a check of
// measure.swift with a known answer (issue #222). The picture is 2064 x 2208 pixels, black around the
// panel. The panel stands K picture pixels to one pattern pixel in the middle of the eye. Each pixel
// takes one bilinear sample of the pattern, as the compositor takes one sample with no super sampling.
// The samples move by 0.31 of a pixel, so the grid of the picture does not meet the pattern's pixels
// by chance.
//
// The headset's picture carries the lens correction: a point at R pixels from the middle of the eye
// shows the pattern from R (1 + BARREL (R / 1000)^2) pixels out. Red and blue take SHIFT more and less
// of that correction, as the lenses spread the colors. ANGLE turns the panel in degrees. With BARREL,
// SHIFT and ANGLE at 0 the picture is a plain scaling of the pattern, which measure.swift reads
// exactly through its four squares.
//
// Usage: swift scripts/sharpness/lens.swift PATTERN.png OUT.png K [BARREL] [SHIFT] [ANGLE]
//   for example K 0.6, BARREL 0.05, SHIFT 0.003, ANGLE 0.5
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
guard args.count >= 4, let k = Double(args[3]) else {
    print("usage: swift scripts/sharpness/lens.swift PATTERN.png OUT.png K [BARREL] [SHIFT] [ANGLE]")
    exit(2)
}
let barrel = args.count > 4 ? Double(args[4])! : 0
let shift = args.count > 5 ? Double(args[5])! : 0
let angle = (args.count > 6 ? Double(args[6])! : 0) * Double.pi / 180
guard let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: args[1]) as CFURL, nil),
      let image = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
    print("unreadable pattern")
    exit(2)
}
let (pw, ph) = (image.width, image.height)
var pattern = [UInt8](repeating: 0, count: pw * ph * 4)
CGContext(data: &pattern, width: pw, height: ph, bitsPerComponent: 8, bytesPerRow: pw * 4,
          space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
    .draw(image, in: CGRect(x: 0, y: 0, width: pw, height: ph))

// One channel of the pattern at a point between pixel centers, or nil outside the pattern
func sample(_ x: Double, _ y: Double, _ channel: Int) -> Double? {
    guard x >= 0, y >= 0, x < Double(pw), y < Double(ph) else { return nil }
    let fx = min(max(x - 0.5, 0), Double(pw - 1)), fy = min(max(y - 0.5, 0), Double(ph - 1))
    let x0 = Int(fx), y0 = Int(fy), x1 = min(x0 + 1, pw - 1), y1 = min(y0 + 1, ph - 1)
    let ax = fx - Double(x0), ay = fy - Double(y0)
    func at(_ x: Int, _ y: Int) -> Double { Double(pattern[4 * (y * pw + x) + channel]) }
    return (at(x0, y0) * (1 - ax) + at(x1, y0) * ax) * (1 - ay) + (at(x0, y1) * (1 - ax) + at(x1, y1) * ax) * ay
}

let (w, h) = (2064, 2208)
let (cx, cy) = (Double(w) / 2, Double(h) / 2)
var out = [UInt8](repeating: 0, count: w * h * 4)
for y in 0..<h {
    for x in 0..<w {
        let (dx, dy) = (Double(x) + 0.31 - cx, Double(y) + 0.31 - cy)
        let r2 = (dx * dx + dy * dy) / 1e6
        let o = 4 * (y * w + x)
        out[o + 3] = 255
        for channel in 0..<3 {
            let spread = channel == 0 ? 1 + shift : channel == 2 ? 1 - shift : 1
            let grow = 1 + barrel * r2 * spread
            let (ux, uy) = (dx * grow, dy * grow)
            let (rx, ry) = (ux * cos(angle) - uy * sin(angle), ux * sin(angle) + uy * cos(angle))
            if let v = sample(Double(pw) / 2 + rx / k, Double(ph) / 2 + ry / k, channel) {
                out[o + channel] = UInt8(max(0, min(255, v.rounded())))
            }
        }
    }
}
let context = CGContext(data: &out, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                        space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
let destination = CGImageDestinationCreateWithURL(URL(fileURLWithPath: args[2]) as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(destination, context.makeImage()!, nil)
guard CGImageDestinationFinalize(destination) else {
    print("could not write \(args[2])")
    exit(1)
}
