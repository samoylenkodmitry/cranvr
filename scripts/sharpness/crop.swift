// Cuts the test pattern out of a headset capture, so the measure can run again on it later without
// the capture (issue #222). A capture may show the user's room and goes away at once
// (scripts/capture-check.py). The crop keeps only the pixels within MARGIN pixels of the quadrangle of
// the pattern's four squares, which measure.swift found and wrote to its JSON. Every other pixel of the
// crop is black. The pattern spans more than 500 of its pixels beyond the squares on each side, so the
// kept pixels show only the panel. OUT.json records where the crop lies in the capture, since the
// lenses' distortion depends on the place in the eye's picture.
//
// Usage: swift scripts/sharpness/crop.swift CAPTURE.png MEASURE.json OUT.png [MARGIN]
//   MARGIN  in the capture's pixels, 40 by default
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
guard args.count >= 4 else {
    print("usage: swift scripts/sharpness/crop.swift CAPTURE.png MEASURE.json OUT.png [MARGIN]")
    exit(2)
}
let margin = args.count > 4 ? Double(args[4])! : 40
guard let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: args[1]) as CFURL, nil),
      let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
      let data = FileManager.default.contents(atPath: args[2]),
      let measured = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
      let markers = measured["markers"] as? [[Double]], markers.count == 4 else {
    print("unreadable capture or measure")
    exit(2)
}
// The squares in the pattern's order: top left, top right, bottom left, bottom right. The quadrangle
// runs around them in turn.
let quad = [markers[0], markers[1], markers[3], markers[2]].map { (x: $0[0], y: $0[1]) }
let (width, height) = (image.width, image.height)
let x0 = max(Int(quad.map(\.x).min()! - margin), 0), x1 = min(Int(quad.map(\.x).max()! + margin) + 1, width)
let y0 = max(Int(quad.map(\.y).min()! - margin), 0), y1 = min(Int(quad.map(\.y).max()! + margin) + 1, height)
guard x1 > x0, y1 > y0 else {
    print("the squares lie outside the capture")
    exit(2)
}
var pixels = [UInt8](repeating: 0, count: width * height * 4)
let context = CGContext(data: &pixels, width: width, height: height, bitsPerComponent: 8, bytesPerRow: width * 4,
                        space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
context.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))

// The distance of a point outside a convex quadrangle to it, or 0 inside
func outside(_ x: Double, _ y: Double) -> Double {
    var far = 0.0
    for i in 0..<4 {
        let a = quad[i], b = quad[(i + 1) % 4]
        let (ex, ey) = (b.x - a.x, b.y - a.y)
        // The quadrangle runs clockwise on the screen, so its inside lies right of each edge
        let side = (ex * (y - a.y) - ey * (x - a.x)) / hypot(ex, ey)
        far = max(far, -side)
    }
    return far
}
let (w, h) = (x1 - x0, y1 - y0)
var crop = [UInt8](repeating: 0, count: w * h * 4)
for y in 0..<h {
    for x in 0..<w {
        let o = 4 * (y * w + x)
        crop[o + 3] = 255
        guard outside(Double(x0 + x) + 0.5, Double(y0 + y) + 0.5) <= margin else { continue }
        let i = 4 * ((y0 + y) * width + x0 + x)
        (crop[o], crop[o + 1], crop[o + 2]) = (pixels[i], pixels[i + 1], pixels[i + 2])
    }
}
let out = CGContext(data: &crop, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                    space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
let destination = CGImageDestinationCreateWithURL(URL(fileURLWithPath: args[3]) as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(destination, out.makeImage()!, nil)
guard CGImageDestinationFinalize(destination) else {
    print("could not write \(args[3])")
    exit(1)
}
let place: [String: Any] = ["origin": [x0, y0], "capture": [width, height], "margin": margin]
try JSONSerialization.data(withJSONObject: place, options: [.sortedKeys])
    .write(to: URL(fileURLWithPath: args[3].replacingOccurrences(of: ".png", with: "") + ".json"))
print("crop \(w) x \(h) at \(x0), \(y0) of the \(width) x \(height) capture")
