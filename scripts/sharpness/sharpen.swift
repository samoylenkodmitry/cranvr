// Writes a picture after an unsharp mask on each color channel: out = in + AMOUNT * (in - blur), with a
// Gaussian blur of SIGMA pixels (issue #222). headset-check.sh shows it in place of the test pattern
// (CRANVR_SHARPNESS_SHOW) while the measure reads the plain pattern: the stream at 3840 pixels keeps
// still text whole, so the headset then shows what a sharpen of the decoded picture in the client
// would give before the compositor samples it.
//
// Usage: swift scripts/sharpness/sharpen.swift IN.png OUT.png SIGMA AMOUNT
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers
let a = CommandLine.arguments
let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: a[1]) as CFURL, nil)!
let img = CGImageSourceCreateImageAtIndex(src, 0, nil)!
let w = img.width, h = img.height
var bytes = [UInt8](repeating: 0, count: w * h * 4)
let space = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: &bytes, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4, space: space, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
ctx.draw(img, in: CGRect(x: 0, y: 0, width: w, height: h))
let sigma: Double = Double(a[3])!
let amount: Float = Float(a[4])!
let r: Int = Int((3.0 * sigma).rounded(.up))
var k: [Float] = []
for i in -r...r { k.append(Float(exp(-Double(i * i) / (2.0 * sigma * sigma)))) }
let total: Float = k.reduce(0, +)
k = k.map { $0 / total }
var out = bytes
var chan = [Float](repeating: 0, count: w * h)
var tmp = [Float](repeating: 0, count: w * h)
var blur = [Float](repeating: 0, count: w * h)
for c in 0..<3 {
  for i in 0..<(w * h) { chan[i] = Float(bytes[4 * i + c]) }
  for y in 0..<h {
    for x in 0..<w {
      var s: Float = 0
      for i in -r...r { s += k[i + r] * chan[y * w + min(max(x + i, 0), w - 1)] }
      tmp[y * w + x] = s
    }
  }
  for y in 0..<h {
    for x in 0..<w {
      var s: Float = 0
      for i in -r...r { s += k[i + r] * tmp[min(max(y + i, 0), h - 1) * w + x] }
      blur[y * w + x] = s
    }
  }
  for i in 0..<(w * h) {
    let v: Float = chan[i] + amount * (chan[i] - blur[i])
    out[4 * i + c] = UInt8(max(0, min(255, v.rounded())))
  }
}
let octx = CGContext(data: &out, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4, space: space, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: a[2]) as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(dest, octx.makeImage()!, nil)
CGImageDestinationFinalize(dest)
