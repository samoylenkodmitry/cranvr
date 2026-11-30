// Makes the test pattern of a display panel's sharpness (issue #222) and writes it with its layout.
//
// The pattern is a desktop of 3840 x 2160 pixels at 1x, as a 4K display with its UI at 1x shows it. Two
// blocks stand at its middle: black on white on the left, white on black on the right. Each block holds
// gratings of lines one and two pixels wide and rows of text from 8 to 16 points, which macOS draws one
// pixel to a point at 1x. A colored row in each block shows what the chroma does to text. A colored
// square stands at each corner of the two blocks, so a script finds the pattern in any picture of it
// (scripts/sharpness/measure.swift). The rest is mid grey.
//
// Usage: swift scripts/sharpness/pattern.swift OUT_DIR [--scale 1|2] [--loupe | --side | --window]
//   writes OUT_DIR/pattern.png and OUT_DIR/pattern.json (the place of each element in pixels)
//   --scale N  draws text and line gratings at N times scale (default 1; 2 matches macOS HiDPI 2x)
//   --loupe    fits both blocks and all four markers inside the center 768 x 432 loupe crop
//   --side     places the same compact blocks near the right edge (u = 0.90) to measure panel sides
//   --window   writes a 1600 x 1000 1x window pattern for lifted-window sharpness proofs
import AppKit
import CoreGraphics
import CoreText
import Foundation
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
let usage = "usage: swift scripts/sharpness/pattern.swift OUT_DIR [--scale 1|2] [--loupe | --side | --window]"
guard args.count >= 2 else {
    print(usage)
    exit(2)
}
var scale = 1
var loupe = false
var side = false
var windowPattern = false
var argIndex = 2
while argIndex < args.count {
    switch args[argIndex] {
    case "--loupe":
        loupe = true
        argIndex += 1
    case "--side":
        side = true
        argIndex += 1
    case "--window":
        windowPattern = true
        argIndex += 1
    case "--scale":
        guard argIndex + 1 < args.count, let parsed = Int(args[argIndex + 1]), (1...2).contains(parsed) else {
            print(usage)
            exit(2)
        }
        scale = parsed
        argIndex += 2
    default:
        print(usage)
        exit(2)
    }
}
if [loupe, side, windowPattern].filter({ $0 }).count > 1 {
    print("cannot combine --loupe, --side and --window")
    exit(2)
}
let compact = loupe || side
if (compact || windowPattern) && scale != 1 {
    print("cannot combine \(loupe ? "--loupe" : (side ? "--side" : "--window")) with --scale \(scale)")
    exit(2)
}
let width = windowPattern ? 1600 : 3840
let height = windowPattern ? 1000 : 2160
let out = URL(fileURLWithPath: args[1], isDirectory: true)
try FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)

// The bitmap context draws with y up. The layout's rectangles use y down from the top, as a picture does.
let space = CGColorSpace(name: CGColorSpace.sRGB)!
let ctx = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: width * 4, space: space,
                    bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
ctx.setShouldAntialias(true)
ctx.setAllowsFontSmoothing(false)
ctx.interpolationQuality = .none

func fill(_ x: Int, _ y: Int, _ w: Int, _ h: Int, _ rgb: (CGFloat, CGFloat, CGFloat)) {
    ctx.setFillColor(red: rgb.0, green: rgb.1, blue: rgb.2, alpha: 1)
    ctx.fill(CGRect(x: x, y: height - y - h, width: w, height: h))
}

// Draws `text` with its baseline at pixel row `baseline` from the top and returns the width in pixels.
func draw(_ text: String, size: CGFloat, x: Int, baseline: Int, rgb: (CGFloat, CGFloat, CGFloat)) -> Double {
    let font = CTFontCreateUIFontForLanguage(.system, size, nil)!
    let color = CGColor(srgbRed: rgb.0, green: rgb.1, blue: rgb.2, alpha: 1)
    let attributes: [NSAttributedString.Key: Any] = [.font: font, .foregroundColor: color]
    let line = CTLineCreateWithAttributedString(NSAttributedString(string: text, attributes: attributes))
    ctx.textPosition = CGPoint(x: CGFloat(x), y: CGFloat(height - baseline))
    CTLineDraw(line, ctx)
    return CTLineGetTypographicBounds(line, nil, nil, nil)
}

// The row of "minimum" that fits in `room` pixels at `size`
func row(size: CGFloat, room: Int) -> String {
    let font = CTFontCreateUIFontForLanguage(.system, size, nil)!
    let word = CTLineCreateWithAttributedString(NSAttributedString(string: "minimum ", attributes: [.font: font]))
    return String(repeating: "minimum ", count: Int(Double(room) / CTLineGetTypographicBounds(word, nil, nil, nil))).trimmingCharacters(in: .whitespaces)
}

func xHeight(_ size: CGFloat) -> Double {
    Double(CTFontGetXHeight(CTFontCreateUIFontForLanguage(.system, size, nil)!))
}

var elements: [[String: Any]] = []
let grey: (CGFloat, CGFloat, CGFloat) = (0.5, 0.5, 0.5)
fill(0, 0, width, height, grey)

// The two blocks: left black on white, right white on black
let blockW = compact ? 338 : (windowPattern ? 720 : 800)
let blockH = compact ? 360 : (windowPattern ? 640 : 940)
let top = compact ? 900 : (windowPattern ? 180 : 610)
let gap = compact ? 12 : (windowPattern ? 16 : 20)
let centerX = side ? Int(Double(width) * 0.9) : width / 2
let lefts = [centerX - gap / 2 - blockW, centerX + gap / 2]
let markerSize = compact ? 24 : (windowPattern ? 28 : 32)
let markerGap = compact ? 4 : (windowPattern ? 6 : 8)
let markerColors: [(String, (CGFloat, CGFloat, CGFloat))] = [("red", (1, 0, 0)), ("green", (0, 1, 0)), ("blue", (0, 0, 1)), ("magenta", (1, 0, 1))]
let corners = [(lefts[0] - markerSize - markerGap, top - markerSize - markerGap), (lefts[1] + blockW + markerGap, top - markerSize - markerGap),
               (lefts[0] - markerSize - markerGap, top + blockH + markerGap), (lefts[1] + blockW + markerGap, top + blockH + markerGap)]
for ((name, rgb), (x, y)) in zip(markerColors, corners) {
    fill(x, y, markerSize, markerSize, rgb)
    elements.append(["kind": "marker", "color": name, "center": [Double(x) + Double(markerSize) / 2, Double(y) + Double(markerSize) / 2]])
}

let sizes: [CGFloat] = [8, 9, 10, 11, 12, 13, 14, 16]
for (index, left) in lefts.enumerated() {
    let dark = index == 1
    let paper: (CGFloat, CGFloat, CGFloat) = dark ? (0, 0, 0) : (1, 1, 1)
    let ink: (CGFloat, CGFloat, CGFloat) = dark ? (1, 1, 1) : (0, 0, 0)
    let polarity = dark ? "white_on_black" : "black_on_white"
    fill(left, top, blockW, blockH, paper)
    let pad = compact ? 10 : (windowPattern ? 16 : 20)
    let (lw, lh) = compact ? (60, 28) : (windowPattern ? (110, 52) : (120, 60))
    let levelTop = top + (compact ? 8 : (windowPattern ? 16 : 20))
    // The levels: the paper itself and a box of ink
    elements.append(["kind": "level", "polarity": polarity, "level": "paper", "rect": [left + pad, levelTop, lw, lh]])
    let inkX = left + pad + lw + (compact ? 10 : (windowPattern ? 16 : 20))
    fill(inkX, levelTop, lw, lh, ink)
    let inset = compact ? 4 : (windowPattern ? 8 : 10)
    elements.append(["kind": "level", "polarity": polarity, "level": "ink", "rect": [inkX + inset, levelTop + inset, lw - 2 * inset, lh - 2 * inset]])
    // Gratings: lines across (they vary along x) of 1 and 2 points, then lines along of 1 point
    let gy = top + (compact ? 42 : (windowPattern ? 84 : 100))
    let (gw, gh, gStep) = compact ? (96, 52, 106) : (windowPattern ? (216, 140, 236) : (240, 160, 260))
    for (n, (basePeriod, axis)) in [(2, "x"), (4, "x"), (2, "y")].enumerated() {
        let period = basePeriod * scale
        let gx = left + pad + n * gStep
        for i in 0..<(axis == "x" ? gw : gh) where i % period < period / 2 {
            if axis == "x" { fill(gx + i, gy, 1, gh, ink) } else { fill(gx, gy + i, gw, 1, ink) }
        }
        elements.append(["kind": "grating", "polarity": polarity, "period": period, "axis": axis, "rect": [gx, gy, gw, gh]])
    }
    // Rows of text, each a word whose letters are all stems and gaps
    let pxScale = CGFloat(scale)
    var baseline = gy + gh + (compact ? 8 : (windowPattern ? 32 : (scale == 1 ? 40 : 24)))
    let lineScale = compact ? 1.8 : 1.9
    for size in sizes {
        let pxSize = size * pxScale
        baseline += Int(pxSize * lineScale)
        let w = draw(row(size: pxSize, room: blockW - 2 * pad), size: pxSize, x: left + pad, baseline: baseline, rgb: ink)
        let xh = xHeight(pxSize)
        // The band through the middle of the x-height, where m, i, n and u are only stems
        let bandTop = Double(baseline) - xh * 0.7, bandH = max(1.0, xh * 0.4)
        elements.append(["kind": "text", "polarity": polarity, "size": Double(size), "color": dark ? "white" : "black",
                         "rect": [Double(left + pad), bandTop, w, bandH]])
    }
    // A colored row: blue on white, yellow on black, the colors that 4:2:0 blurs most
    let colorPx = 12 * pxScale
    baseline += compact ? 28 : (windowPattern ? 36 : (scale == 1 ? 40 : 48))
    let colored: (CGFloat, CGFloat, CGFloat) = dark ? (1, 1, 0) : (0, 0, 1)
    let w = draw(row(size: colorPx, room: blockW - 2 * pad), size: colorPx, x: left + pad, baseline: baseline, rgb: colored)
    elements.append(["kind": "text", "polarity": polarity, "size": 12.0, "color": dark ? "yellow" : "blue",
                     "rect": [Double(left + pad), Double(baseline) - xHeight(colorPx) * 0.7, w, max(1.0, xHeight(colorPx) * 0.4)]])
    // A line for a person's eye: the words of a call's toolbar at 12 points
    let shortSample = compact || scale > 1
    let sample12 = shortSample ? "Zoom  Share  Chat  Participants  Record" : "Zoom  Share  Chat  Participants  Record  Reactions"
    let sample16 = shortSample ? "Zoom  Share  Chat  Participants" : "Zoom  Share  Chat  Participants  Record  Reactions"
    baseline += compact ? 26 : (windowPattern ? 36 : (scale == 1 ? 40 : 48))
    _ = draw(sample12, size: 12 * pxScale, x: left + pad, baseline: baseline, rgb: ink)
    baseline += compact ? 24 : (windowPattern ? 28 : (scale == 1 ? 30 : 48))
    _ = draw(sample16, size: 16 * pxScale, x: left + pad, baseline: baseline, rgb: ink)
}

let image = ctx.makeImage()!
let png = out.appendingPathComponent("pattern.png")
let dest = CGImageDestinationCreateWithURL(png as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(dest, image, nil)
guard CGImageDestinationFinalize(dest) else { print("pattern.png not written"); exit(1) }
var layout: [String: Any] = ["size": [width, height], "elements": elements]
if scale != 1 { layout["scale"] = scale }
let json = try JSONSerialization.data(withJSONObject: layout, options: [.prettyPrinted, .sortedKeys])
try json.write(to: out.appendingPathComponent("pattern.json"))
print("wrote \(png.path) and pattern.json: \(elements.count) elements")
