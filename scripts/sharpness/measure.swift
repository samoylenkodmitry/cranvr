// Measures how sharp the test pattern of scripts/sharpness/pattern.swift is in a picture of it: a headset
// capture, a decoded picture of the display's stream or the pattern itself (issue #222).
//
// The script finds the four colored squares of the pattern and maps the pattern onto the picture with the
// projection that they give. Of the patches of each square's color, it takes the four whose projection
// finds the pattern's paper and ink in place. A headset capture carries the lenses' correction, which
// bends the panel: a projection of four squares misses the middle of the pattern by up to 60 pixels. So
// the script matches tiles of the pattern against the picture near the projection's place and fits a
// smooth shift of the pattern's grid to their offsets (the registration). Each row of text then gets its
// own small shift as well.
//
// The script reads the green channel: the lenses' correction moves red and blue apart from green. It
// reads the text in sRGB levels, which the eye sees about evenly from dark to light: a blur of a video
// picture, which the decoder and the compositor filter as sRGB levels, then closes black and white
// letters alike. It gives the share in linear light beside it, and the gratings in linear light, since
// the contrast of lines is a matter of light. It prints:
//   - scale: the picture's pixels to one pixel of the pattern, across;
//   - the registration: how many tiles matched, the largest shift and the tiles' spread around the fit;
//   - the contrast of each grating (lines of 1 and 2 pixels) as a share of the pattern's own contrast:
//     the largest amplitude near the grating's frequency over the picture's range from ink to paper;
//   - for each row of text, the share of the gaps between stems that stay open (the gap is at least 25 %
//     of the range from ink to paper lighter than the stems beside it, for dark ink) and the median gap,
//     then the same share in linear light;
//   - the smallest text size whose letters stay apart: the smallest size from which every larger black
//     or white row keeps 90 % of its gaps open.
// The pattern itself gives 100 % for every grating. A gap that is closed in the pattern counts as closed.
//
// Usage: swift scripts/sharpness/measure.swift PICTURE PATTERN_DIR [--eye left | --frame] [--json OUT]
//   PICTURE   a PNG, a raw screencap of `adb exec-out screencap` (no -p) or a PGM of luma
//   --eye     looks only at the left half of a headset capture, the left eye
//   --frame   the picture is the whole display at any size, such as a decoded picture of its stream:
//             the script maps the pattern by the sizes and looks for no squares or tiles
//   --json    writes the numbers to OUT as JSON as well, with the squares' places in the picture and
//             the sRGB level along each black and white row of text on the pattern's grid
// It exits 3 when it does not find the pattern: no projection puts light paper and dark ink in the left
// block and the reverse in the right block, each 40 levels of 255 apart.
import CoreGraphics
import Foundation
import ImageIO

struct Picture {
    let width: Int, height: Int
    // The green channel (the luma of a PGM) as sRGB levels and as linear light, both on a scale of 255
    var level: [Float]
    var light: [Float]
    var rgb: [UInt8]

    init?(path: String) {
        guard let data = FileManager.default.contents(atPath: path), data.count > 16 else { return nil }
        var w = 0, h = 0
        var bytes: [UInt8]
        if data.starts(with: [0x50, 0x35]) {
            // A binary PGM of luma, as the probe writes it (`--save-display`)
            let fields = String(decoding: data.prefix(64), as: UTF8.self).split(whereSeparator: \.isWhitespace).prefix(4)
            guard fields.count == 4, let fw = Int(fields[1]), let fh = Int(fields[2]) else { return nil }
            (w, h) = (fw, fh)
            let luma = [UInt8](data.suffix(w * h))
            bytes = [UInt8](repeating: 255, count: w * h * 4)
            for i in 0..<(w * h) { (bytes[4 * i], bytes[4 * i + 1], bytes[4 * i + 2]) = (luma[i], luma[i], luma[i]) }
        } else if data.starts(with: [0x89, 0x50, 0x4e, 0x47]) {
            guard let src = CGImageSourceCreateWithData(data as CFData, nil), let img = CGImageSourceCreateImageAtIndex(src, 0, nil) else { return nil }
            (w, h) = (img.width, img.height)
            bytes = [UInt8](repeating: 0, count: w * h * 4)
            let ctx = CGContext(data: &bytes, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                                space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
            ctx.draw(img, in: CGRect(x: 0, y: 0, width: w, height: h))
        } else {
            // A raw screencap: width, height and format as 32-bit words, sometimes a color space, then RGBA
            let words = data.withUnsafeBytes { Array($0.bindMemory(to: UInt32.self).prefix(4)) }
            (w, h) = (Int(words[0]), Int(words[1]))
            let header = data.count - w * h * 4
            guard header == 12 || header == 16 else { return nil }
            bytes = [UInt8](data.subdata(in: header..<data.count))
        }
        (width, height, rgb) = (w, h, bytes)
        let toLight = (0..<256).map { v -> Float in
            let c = Float(v) / 255
            return 255 * (c <= 0.04045 ? c / 12.92 : powf((c + 0.055) / 1.055, 2.4))
        }
        level = (0..<(w * h)).map { Float(bytes[4 * $0 + 1]) }
        light = (0..<(w * h)).map { toLight[Int(bytes[4 * $0 + 1])] }
    }

    // The level at a point between pixel centers, by bilinear interpolation
    func sample(_ x: Double, _ y: Double, _ linear: Bool) -> Float {
        let fx = min(max(x - 0.5, 0), Double(width - 1)), fy = min(max(y - 0.5, 0), Double(height - 1))
        let x0 = Int(fx), y0 = Int(fy)
        let x1 = min(x0 + 1, width - 1), y1 = min(y0 + 1, height - 1)
        let ax = Float(fx - Double(x0)), ay = Float(fy - Double(y0))
        return linear ? mix(light, x0, x1, y0, y1, ax, ay) : mix(level, x0, x1, y0, y1, ax, ay)
    }

    // The picture with its levels averaged over a square of 2 `radius` + 1 pixels. The registration matches
    // such copies: the stems of a row repeat every few pixels and would match one stem away, while
    // the blur leaves only words and rows, which match in one place.
    func smoothed(_ radius: Int) -> Picture {
        var copy = self
        guard radius > 0 else { return copy }
        var line: [Float] = []
        // Along the rows, then along the columns: each pass runs a sum of the window over one line
        for (lines, step, count) in [(height, 1, width), (width, width, height)] {
            for index in 0..<lines {
                let base = step == 1 ? index * width : index
                line = (0..<count).map { copy.level[base + $0 * step] }
                var sum = line[0...min(radius, count - 1)].reduce(0, +)
                for i in 0..<count {
                    copy.level[base + i * step] = sum / Float(min(i + radius, count - 1) - max(i - radius, 0) + 1)
                    if i + radius + 1 < count { sum += line[i + radius + 1] }
                    if i - radius >= 0 { sum -= line[i - radius] }
                }
            }
        }
        return copy
    }

    private func mix(_ plane: [Float], _ x0: Int, _ x1: Int, _ y0: Int, _ y1: Int, _ ax: Float, _ ay: Float) -> Float {
        let top = plane[y0 * width + x0] * (1 - ax) + plane[y0 * width + x1] * ax
        let bottom = plane[y1 * width + x0] * (1 - ax) + plane[y1 * width + x1] * ax
        return top * (1 - ay) + bottom * ay
    }
}

// A smooth shift of the pattern's grid, in pattern pixels: a polynomial of the third order in x and y
// that the tiles' offsets give by least squares
struct Field {
    let center: (Double, Double), span: Double
    var cx: [Double], cy: [Double]

    func terms(_ x: Double, _ y: Double, _ count: Int) -> [Double] {
        let (u, v) = ((x - center.0) / span, (y - center.1) / span)
        return Array([1, u, v, u * u, u * v, v * v, u * u * u, u * u * v, u * v * v, v * v * v].prefix(count))
    }

    // Runs for every sample of the picture, so it allocates nothing: the coefficients hold all ten terms
    func offset(_ x: Double, _ y: Double) -> (Double, Double) {
        let (u, v) = ((x - center.0) / span, (y - center.1) / span)
        func sum(_ c: [Double]) -> Double {
            c[0] + c[1] * u + c[2] * v + c[3] * u * u + c[4] * u * v + c[5] * v * v
                + c[6] * u * u * u + c[7] * u * u * v + c[8] * u * v * v + c[9] * v * v * v
        }
        return (sum(cx), sum(cy))
    }

    // The fit to (x, y, dx, dy) with as many terms as the points carry, at most `most`: 10, 6, 3 or 1
    init?(center: (Double, Double), span: Double, points: [(Double, Double, Double, Double)], terms most: Int) {
        (self.center, self.span) = (center, span)
        // A polynomial of order n needs points in n + 1 rows and n + 1 columns at least
        let lines = min(Set(points.map { Int($0.0) }).count, Set(points.map { Int($0.1) }).count)
        let count = min(most, lines >= 4 ? 10 : lines >= 3 ? 6 : lines >= 2 ? 3 : points.isEmpty ? 0 : 1)
        guard count > 0 else { return nil }
        (cx, cy) = ([Double](repeating: 0, count: count), [Double](repeating: 0, count: count))
        var a = [[Double]](repeating: [Double](repeating: 0, count: count + 2), count: count)
        for (x, y, dx, dy) in points {
            let t = terms(x, y, count)
            for i in 0..<count {
                for j in 0..<count { a[i][j] += t[i] * t[j] }
                a[i][count] += t[i] * dx
                a[i][count + 1] += t[i] * dy
            }
        }
        for col in 0..<count {
            guard let pivot = (col..<count).max(by: { abs(a[$0][col]) < abs(a[$1][col]) }), abs(a[pivot][col]) > 1e-12 else { return nil }
            a.swapAt(col, pivot)
            for row in 0..<count where row != col {
                let f = a[row][col] / a[col][col]
                for k in col..<(count + 2) { a[row][k] -= f * a[col][k] }
            }
        }
        let zeros = [Double](repeating: 0, count: 10 - count)
        cx = (0..<count).map { a[$0][count] / a[$0][$0] } + zeros
        cy = (0..<count).map { a[$0][count + 1] / a[$0][$0] } + zeros
    }
}

// A projection of the plane: the pattern's pixels to the picture's pixels
struct Homography {
    var h: [Double]

    init?(from: [(Double, Double)], to: [(Double, Double)]) {
        var a = [[Double]](repeating: [Double](repeating: 0, count: 9), count: 8)
        for i in 0..<4 {
            let (x, y) = from[i], (u, v) = to[i]
            a[2 * i] = [x, y, 1, 0, 0, 0, -u * x, -u * y, u]
            a[2 * i + 1] = [0, 0, 0, x, y, 1, -v * x, -v * y, v]
        }
        for col in 0..<8 {
            guard let pivot = (col..<8).max(by: { abs(a[$0][col]) < abs(a[$1][col]) }), abs(a[pivot][col]) > 1e-12 else { return nil }
            a.swapAt(col, pivot)
            for row in 0..<8 where row != col {
                let f = a[row][col] / a[col][col]
                for k in col..<9 { a[row][k] -= f * a[col][k] }
            }
        }
        h = (0..<8).map { a[$0][8] / a[$0][$0] } + [1]
    }

    func map(_ x: Double, _ y: Double) -> (Double, Double) {
        let w = h[6] * x + h[7] * y + h[8]
        return ((h[0] * x + h[1] * y + h[2]) / w, (h[3] * x + h[4] * y + h[5]) / w)
    }
}

// Finds the patches of a marker's color, the largest first: their centers and sizes in pixels
func findMarkers(_ picture: Picture, color: String, columns: Range<Int>) -> [(Double, Double, Int)] {
    let (w, h) = (picture.width, picture.height)
    func matches(_ i: Int) -> Bool {
        let r = Int(picture.rgb[4 * i]), g = Int(picture.rgb[4 * i + 1]), b = Int(picture.rgb[4 * i + 2])
        switch color {
        case "red": return r > 120 && g < 90 && b < 90 && r - max(g, b) > 70
        case "green": return g > 120 && r < 90 && b < 90 && g - max(r, b) > 70
        case "blue": return b > 120 && r < 90 && g < 90 && b - max(r, g) > 70
        default: return r > 120 && b > 120 && g < 90 && min(r, b) - g > 70
        }
    }
    var seen = [Bool](repeating: false, count: w * h)
    var found: [(Double, Double, Int)] = []
    var stack: [Int] = []
    for y in 0..<h {
        for x in columns where !seen[y * w + x] {
            let start = y * w + x
            seen[start] = true
            guard matches(start) else { continue }
            stack = [start]
            var (sx, sy, n) = (0.0, 0.0, 0)
            while let i = stack.popLast() {
                let (px, py) = (i % w, i / w)
                sx += Double(px) + 0.5
                sy += Double(py) + 0.5
                n += 1
                for (nx, ny) in [(px - 1, py), (px + 1, py), (px, py - 1), (px, py + 1)] where columns.contains(nx) && ny >= 0 && ny < h {
                    let j = ny * w + nx
                    if !seen[j] {
                        seen[j] = true
                        if matches(j) { stack.append(j) }
                    }
                }
            }
            if n >= 4 { found.append((sx / Double(n), sy / Double(n), n)) }
        }
    }
    return Array(found.sorted { $0.2 > $1.2 }.prefix(3))
}

// The pattern in a picture: where it lies and how its elements read
struct View {
    let picture: Picture
    let map: Homography
    var field: Field? = nil
    // The levels in linear light, or as sRGB
    var linear = false

    func at(_ x: Double, _ y: Double) -> Float {
        let (dx, dy) = field?.offset(x, y) ?? (0, 0)
        let (u, v) = map.map(x + dx, y + dy)
        return picture.sample(u, v, linear)
    }

    // The same view in linear light or in sRGB
    func reading(linear: Bool) -> View {
        var view = self
        view.linear = linear
        return view
    }

    // The mean level over a rectangle of the pattern, `inset` pixels in from its sides, so that blur and
    // a registration a pixel off do not reach the mean
    func mean(_ r: [Double], inset: Double = 0) -> Float {
        var (sum, n) = (Float(0), 0)
        for y in stride(from: r[1] + inset + 0.5, to: r[1] + r[3] - inset, by: 1.0) {
            for x in stride(from: r[0] + inset + 0.5, to: r[0] + r[2] - inset, by: 1.0) {
                sum += at(x, y)
                n += 1
            }
        }
        return sum / Float(max(n, 1))
    }

    // The level along x through a band of the pattern, at `step` pixels, averaged over the band's height,
    // moved by `dx` and `dy` pixels
    func rowProfile(_ r: [Double], step: Double, dx: Double = 0, dy: Double = 0) -> [Float] {
        let rows = stride(from: r[1] + 0.25, to: r[1] + max(r[3], 0.5), by: 0.5).map { $0 + dy }
        return stride(from: r[0], to: r[0] + r[2], by: step).map { x in
            rows.reduce(Float(0)) { $0 + at(x + dx, $1) } / Float(rows.count)
        }
    }

    // The level across a grating, averaged along its lines
    func gratingProfile(_ r: [Double], axis: String, step: Double) -> [Float] {
        let inset = 8.0
        if axis == "x" {
            let ys = stride(from: r[1] + inset, to: r[1] + r[3] - inset, by: 1.0).map { $0 }
            return stride(from: r[0] + inset, to: r[0] + r[2] - inset, by: step).map { x in ys.reduce(Float(0)) { $0 + at(x, $1) } / Float(ys.count) }
        }
        let xs = stride(from: r[0] + inset, to: r[0] + r[2] - inset, by: 1.0).map { $0 }
        return stride(from: r[1] + inset, to: r[1] + r[3] - inset, by: step).map { y in xs.reduce(Float(0)) { $0 + at($1, y) } / Float(xs.count) }
    }
}

// The offset of the pattern's grid at which a tile of the picture matches the pattern best, within
// `reach` pixels of `around`, and that match's correlation. The search runs on a grid of `step`
// pixels, then climbs in smaller steps. A tile with too little detail gives none. So does a tile with
// a second peak of the match, `rival` pixels or more away from the best one, that matches nearly as
// well, as a grating does one period away.
func align(_ view: View, _ reference: View, _ tile: [Double], around: (Double, Double), reach: Double, step: Double, rival: Double) -> (dx: Double, dy: Double, match: Double)? {
    let xs = stride(from: tile[0] + 1, to: tile[0] + tile[2], by: 2.0).map { $0 }
    let ys = stride(from: tile[1] + 1, to: tile[1] + tile[3], by: 2.0).map { $0 }
    let ref = ys.flatMap { y in xs.map { x in reference.at(x, y) } }
    let mean = ref.reduce(0, +) / Float(ref.count)
    guard (ref.reduce(Float(0)) { $0 + ($1 - mean) * ($1 - mean) } / Float(ref.count)).squareRoot() >= 20 else { return nil }
    func score(_ dx: Double, _ dy: Double) -> Double {
        correlation(ys.flatMap { y in xs.map { x in view.at(x + dx, y + dy) } }, ref)
    }
    let offsets = stride(from: -reach, through: reach, by: step).map { $0 }
    let n = offsets.count
    let grid = offsets.flatMap { dy in offsets.map { dx in score(around.0 + dx, around.1 + dy) } }
    // The peaks of the grid: points that match at least as well as their eight neighbors
    let peaks = (0..<(n * n)).filter { i in
        let (gx, gy) = (i % n, i / n)
        return (max(gy - 1, 0)...min(gy + 1, n - 1)).allSatisfy { y in
            (max(gx - 1, 0)...min(gx + 1, n - 1)).allSatisfy { x in grid[y * n + x] <= grid[i] }
        }
    }
    // Of two peaks that match alike, the one nearer to `around` counts
    func rank(_ i: Int) -> Double { grid[i] - 1e-6 * hypot(offsets[i % n], offsets[i / n]) }
    guard let top = peaks.max(by: { rank($0) < rank($1) }) else { return nil }
    var best = (dx: around.0 + offsets[top % n], dy: around.1 + offsets[top / n], match: grid[top])
    let second = peaks.filter { hypot(offsets[$0 % n] - offsets[top % n], offsets[$0 / n] - offsets[top / n]) >= rival }.map { grid[$0] }.max() ?? -1
    guard second < best.match - 0.02 else { return nil }
    var move = step / 2
    while move >= 0.125 {
        var moved = true
        while moved {
            moved = false
            for (sx, sy) in [(-1.0, 0.0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1), (-1, 1), (1, -1)] {
                let (dx, dy) = (best.dx + sx * move, best.dy + sy * move)
                guard abs(dx - around.0) <= reach + step, abs(dy - around.1) <= reach + step else { continue }
                let match = score(dx, dy)
                if match > best.match {
                    best = (dx, dy, match)
                    moved = true
                }
            }
        }
        move /= 2
    }
    return best.match >= 0.5 ? best : nil
}

// The registration, in two rounds. In the first, tiles of blurred copies of the picture and the pattern,
// each searched within 48 pixels of the squares' projection, find each tile's place to a pixel. The
// sharp picture then places each tile to an eighth of a pixel within 1.5 pixels of that, less than half
// the distance between two stems. The field fits the tiles' offsets. It drops a tile that stands more
// than `tolerance` pixels off the fit of the others. A tile far from the projection matches the pattern
// less well, and a near peak of its match may win: the second round searches every tile again within
// 4 pixels of the first field, where no other peak competes, and fits the field again. The tiles are
// 80 pixels high, so the rows of text, which span 200 pixels, get three rows of tiles.
func register(_ view: View, _ reference: View, blocks r: [Double], center: (Double, Double), scale: Double) -> (field: Field, tiles: Int, of: Int, largest: Double, spread: Double)? {
    let radius = 3.0
    let blurred = View(picture: view.picture.smoothed(Int((radius * scale).rounded())), map: view.map)
    let pattern = View(picture: reference.picture.smoothed(Int(radius)), map: reference.map)
    let (columns, rows) = (Int((r[2] / 160).rounded(.up)), Int((r[3] / 80).rounded(.up)))
    let (w, h) = (r[2] / Double(columns), r[3] / Double(rows))
    var found: (field: Field, tiles: Int, of: Int, largest: Double, spread: Double)?
    for (reach, step, rival, tolerance) in [(48.0, 2.0, 6.0, 1.0), (4, 1, .infinity, 1.0), (2, 0.5, .infinity, 0.75)] {
        var points: [(Double, Double, Double, Double)] = []
        for row in 0..<rows {
            for column in 0..<columns {
                let tile = [r[0] + Double(column) * w, r[1] + Double(row) * h, w, h]
                let (cx, cy) = (tile[0] + w / 2, tile[1] + h / 2)
                let around = found?.field.offset(cx, cy) ?? (0, 0)
                guard let rough = align(blurred, pattern, tile, around: around, reach: reach, step: step, rival: rival) else { continue }
                let fine = align(view, reference, tile, around: (rough.dx, rough.dy), reach: 1.5, step: 0.5, rival: .infinity) ?? rough
                points.append((cx, cy, fine.dx, fine.dy))
            }
        }
        while true {
            guard let field = Field(center: center, span: 1000, points: points, terms: 10) else { return found }
            let misses = points.map { p -> Double in
                let (fx, fy) = field.offset(p.0, p.1)
                return hypot(p.2 - fx, p.3 - fy)
            }
            if let worst = misses.indices.max(by: { misses[$0] < misses[$1] }), misses[worst] > tolerance, points.count > 4 {
                points.remove(at: worst)
                continue
            }
            let largest = points.map { hypot($0.2, $0.3) }.max() ?? 0
            let spread = (misses.reduce(0) { $0 + $1 * $1 } / Double(max(misses.count, 1))).squareRoot()
            found = (field, points.count, rows * columns, largest, spread)
            break
        }
    }
    return found
}

// The paper and the ink of one block as a projection reads them
func levels(_ view: View, _ elements: [[String: Any]], _ polarity: String) -> (paper: Float, ink: Float) {
    func mean(_ which: String) -> Float {
        view.mean(elements.first { $0["kind"] as? String == "level" && $0["polarity"] as? String == polarity && $0["level"] as? String == which }!["rect"] as! [Double], inset: 6)
    }
    return (mean("paper"), mean("ink"))
}

// How far a projection finds the paper and the ink apart in the pattern's direction: the smaller of the two
// blocks' differences, with light paper in the left block and light ink in the right one
func contrast(_ view: View, _ elements: [[String: Any]]) -> Float {
    let (left, right) = (levels(view, elements, "black_on_white"), levels(view, elements, "white_on_black"))
    return min(left.paper - left.ink, right.ink - right.paper)
}

// The amplitude of one frequency (cycles a pattern pixel) in a profile sampled every `step` pixels
func amplitude(_ p: [Float], frequency: Double, step: Double) -> Double {
    var (re, im) = (0.0, 0.0)
    let mean = Double(p.reduce(0, +)) / Double(p.count)
    for (k, v) in p.enumerated() {
        let phase = 2 * Double.pi * frequency * Double(k) * step
        re += (Double(v) - mean) * cos(phase)
        im += (Double(v) - mean) * sin(phase)
    }
    return 2 * (re * re + im * im).squareRoot() / Double(p.count)
}

func correlation(_ a: [Float], _ b: [Float]) -> Double {
    let n = min(a.count, b.count)
    guard n > 2 else { return 0 }
    let ma = Double(a.prefix(n).reduce(0, +)) / Double(n), mb = Double(b.prefix(n).reduce(0, +)) / Double(n)
    var (ab, aa, bb) = (0.0, 0.0, 0.0)
    for i in 0..<n {
        let (x, y) = (Double(a[i]) - ma, Double(b[i]) - mb)
        ab += x * y
        aa += x * x
        bb += y * y
    }
    return ab / max((aa * bb).squareRoot(), 1e-9)
}

// The gaps between the stems of a row: (gap center, left stem center, right stem center) in samples.
// Runs of light longer than `space` samples are spaces between words and do not count.
func gaps(_ p: [Float], darkInk: Bool, space: Int) -> [(Int, Int, Int)] {
    guard let lo = p.min(), let hi = p.max(), hi - lo > 1 else { return [] }
    let threshold = (lo + hi) / 2
    let ink = p.map { darkInk ? $0 < threshold : $0 > threshold }
    var runs: [(Bool, Int, Int)] = []
    var start = 0
    for i in 1...ink.count where i == ink.count || ink[i] != ink[start] {
        runs.append((ink[start], start, i))
        start = i
    }
    var out: [(Int, Int, Int)] = []
    for i in 1..<max(runs.count - 1, 1) where !runs[i].0 && runs[i - 1].0 && runs[i + 1].0 && runs[i].2 - runs[i].1 <= space {
        let center = { (r: (Bool, Int, Int)) in (r.1 + r.2 - 1) / 2 }
        out.append((center(runs[i]), center(runs[i - 1]), center(runs[i + 1])))
    }
    return out
}

// How far a gap stands out from its stems, as a share of the range from ink to paper
func dips(_ p: [Float], at found: [(Int, Int, Int)], darkInk: Bool, range: Float, window: Int) -> [Double] {
    func pick(_ c: Int, light: Bool) -> Float {
        let part = p[max(c - window, 0)...min(c + window, p.count - 1)]
        return (light == darkInk ? part.max() : part.min()) ?? 0
    }
    return found.map { g, l, r in
        let gap = pick(g, light: true), stems = (pick(l, light: false) + pick(r, light: false)) / 2
        return Double(darkInk ? gap - stems : stems - gap) / Double(max(range, 1))
    }
}

let args = CommandLine.arguments
guard args.count >= 3 else {
    print("usage: swift scripts/sharpness/measure.swift PICTURE PATTERN_DIR [--eye left] [--json OUT]")
    exit(2)
}
let patternDir = URL(fileURLWithPath: args[2], isDirectory: true)
let leftEye = args.contains("--eye")
let wholeFrame = args.contains("--frame")
let jsonOut = args.firstIndex(of: "--json").map { args[$0 + 1] }
guard let picture = Picture(path: args[1]), let reference = Picture(path: patternDir.appendingPathComponent("pattern.png").path),
      let layoutData = FileManager.default.contents(atPath: patternDir.appendingPathComponent("pattern.json").path),
      let layout = try? JSONSerialization.jsonObject(with: layoutData) as? [String: Any],
      let elements = layout["elements"] as? [[String: Any]] else {
    print("unreadable picture or pattern")
    exit(2)
}
let columns = 0..<(leftEye ? picture.width / 2 : picture.width)
let markers = elements.filter { $0["kind"] as? String == "marker" }
let from: [(Double, Double)] = markers.map { let c = $0["center"] as! [Double]; return (c[0], c[1]) }
var to: [(Double, Double)] = []
if wholeFrame, let size = layout["size"] as? [Double] {
    to = from.map { ($0.0 * Double(picture.width) / size[0], $0.1 * Double(picture.height) / size[1]) }
} else {
    // A picture may hold other patches of the squares' colors, such as the host's scene in the room
    // around the panel. Of the largest patches of each color, the four whose projection finds the
    // pattern's levels count. A panel seen at a slant keeps its levels, since a projection maps it whole.
    var candidates: [[(Double, Double, Int)]] = []
    for marker in markers {
        let color = marker["color"] as! String
        let found = findMarkers(picture, color: color, columns: columns)
        guard !found.isEmpty else {
            print("no pattern: the \(color) square is missing")
            exit(3)
        }
        candidates.append(found)
    }
    var best: (contrast: Float, points: [(Double, Double)])?
    for a in candidates[0] { for b in candidates[1] { for c in candidates[2] { for d in candidates[3] {
        let points = [a, b, c, d].map { ($0.0, $0.1) }
        guard let map = Homography(from: from, to: points) else { continue }
        let found = contrast(View(picture: picture, map: map), elements)
        if found > (best?.contrast ?? -.infinity) { best = (found, points) }
    }}}}
    guard let best else {
        print("no pattern: the squares do not span a plane")
        exit(3)
    }
    to = best.points
}
guard let map = Homography(from: from, to: to) else {
    print("no pattern: the squares do not span a plane")
    exit(3)
}
var view = View(picture: picture, map: map)
let identity = View(picture: reference, map: Homography(from: from, to: from)!)
let scale = hypot(to[1].0 - to[0].0, to[1].1 - to[0].1) / hypot(from[1].0 - from[0].0, from[1].1 - from[0].1)

// The squares' places in the picture tell how far the panel moved between two captures
var results: [String: Any] = ["scale": scale, "markers": to.map { [$0.0, $0.1] }]
var lines: [String] = [String(format: "scale %.3f picture pixels to a pattern pixel; %d x %d picture", scale, picture.width, picture.height)]
if !wholeFrame, let size = layout["size"] as? [Double] {
    let rects = elements.filter { $0["kind"] as? String != "marker" }.map { $0["rect"] as! [Double] }
    let (x0, y0) = (rects.map { $0[0] }.min()!, rects.map { $0[1] }.min()!)
    let (x1, y1) = (rects.map { $0[0] + $0[2] }.max()!, rects.map { $0[1] + $0[3] }.max()!)
    if let found = register(view, identity, blocks: [x0, y0, x1 - x0, y1 - y0], center: (size[0] / 2, size[1] / 2), scale: scale) {
        view.field = found.field
        results["registration"] = ["tiles": found.tiles, "of": found.of, "largest": found.largest, "spread": found.spread]
        lines.append(String(format: "registration: %d of %d tiles, shifts up to %.1f px, %.2f px around the fit", found.tiles, found.of, found.largest, found.spread))
    } else {
        lines.append("registration: no tile matched; the squares' projection alone counts")
    }
}
// The paper and the ink of the pattern stand 255 levels apart: a picture that keeps less than 40 of them
// in the registered place holds another picture
let found = contrast(view, elements)
guard found >= 40 else {
    print("no pattern: the paper and the ink stand \(Int(found)) levels apart in the pattern's direction")
    exit(3)
}
let (light, refLight) = (view.reading(linear: true), identity.reading(linear: true))
for polarity in ["black_on_white", "white_on_black"] {
    let darkInk = polarity == "black_on_white"
    let mine = elements.filter { $0["polarity"] as? String == polarity }
    let (paper, ink) = levels(view, elements, polarity)
    let (lightPaper, lightInk) = levels(light, elements, polarity)
    let (refLightPaper, refLightInk) = levels(refLight, elements, polarity)
    let (refPaper, refInk) = levels(identity, elements, polarity)
    let range = abs(paper - ink), refRange = abs(refPaper - refInk)
    let lightRange = abs(lightPaper - lightInk), refLightRange = abs(refLightPaper - refLightInk)
    var out: [String: Any] = ["paper": paper, "ink": ink, "paper_light": lightPaper, "ink_light": lightInk]
    var gratingText: [String] = []
    for g in mine where g["kind"] as? String == "grating" {
        let rect = g["rect"] as! [Double], period = Double(g["period"] as! Int), axis = g["axis"] as! String
        let step = 0.25
        // The panel's scale drifts across the picture by a few percent: the largest amplitude within 5 % of
        // the grating's frequency counts
        let near = stride(from: 0.95, through: 1.05, by: 0.01).map { $0 / period }
        let (p, pr) = (light.gratingProfile(rect, axis: axis, step: step), refLight.gratingProfile(rect, axis: axis, step: step))
        let a = near.map { amplitude(p, frequency: $0, step: step) }.max()!
        let ar = near.map { amplitude(pr, frequency: $0, step: step) }.max()!
        let contrast = (a / Double(max(lightRange, 1))) / (ar / Double(refLightRange))
        let name = "lines \(Int(period / 2)) px \(axis == "x" ? "across" : "along")"
        out[name] = contrast
        gratingText.append(String(format: "%@ %.0f%%", name, 100 * contrast))
    }
    var rows: [[String: Any]] = []
    var rowText: [String] = []
    for t in mine where t["kind"] as? String == "text" {
        let rect = t["rect"] as! [Double], size = t["size"] as! Double, color = t["color"] as! String
        let step = 0.25
        let ref = identity.rowProfile(rect, step: step)
        // The field may stand a part of a pixel off along a row, and a gap between stems is one or two
        // pixels wide: each part of 128 pixels of the row takes the best match within half a pixel each
        // way, across, then down, then across again
        let shifts = stride(from: -0.5, through: 0.5, by: 0.125).map { $0 }
        var parts: [(rect: [Double], dx: Double, dy: Double)] = []
        for x in stride(from: rect[0], to: rect[0] + rect[2], by: 128.0) {
            let part = [x, rect[1], min(128, rect[0] + rect[2] - x), rect[3]]
            let partRef = identity.rowProfile(part, step: step)
            var (dx, dy) = (0.0, 0.0)
            for across in [true, false, true] {
                func match(_ shift: Double) -> Double {
                    correlation(across ? view.rowProfile(part, step: step, dx: shift, dy: dy) : view.rowProfile(part, step: step, dx: dx, dy: shift), partRef)
                }
                let best = shifts.max { match($0) < match($1) }!
                if across { dx = best } else { dy = best }
            }
            parts.append((part, dx, dy))
        }
        let profile = parts.flatMap { view.rowProfile($0.rect, step: step, dx: $0.dx, dy: $0.dy) }
        let lightProfile = parts.flatMap { light.rowProfile($0.rect, step: step, dx: $0.dx, dy: $0.dy) }
        let ink = color == "black" || color == "blue" ? true : color == "white" || color == "yellow" ? false : darkInk
        let pixelScale = layout["scale"] as? Double ?? 1.0
        let found = gaps(ref, darkInk: ink, space: Int(0.3 * size * pixelScale / step))
        let window = Int(0.75 * pixelScale / step)
        func share(_ d: [Double]) -> Double { d.isEmpty ? 0 : Double(d.filter { $0 >= 0.25 }.count) / Double(d.count) }
        let d = dips(lightProfile, at: found, darkInk: ink, range: lightRange, window: window)
        let refD = dips(refLight.rowProfile(rect, step: step), at: found, darkInk: ink, range: refLightRange, window: window)
        let srgb = dips(profile, at: found, darkInk: ink, range: range, window: window)
        let refSrgb = dips(ref, at: found, darkInk: ink, range: refRange, window: window)
        let (open, openLight) = (share(srgb), share(d))
        let median = srgb.sorted()[srgb.count / 2], medianLight = d.sorted()[d.count / 2]
        var row: [String: Any] = ["size": size, "color": color, "gaps": d.count, "open": open, "median_gap": median,
                                  "open_light": openLight, "median_gap_light": medianLight, "shifts": parts.map { [$0.dx, $0.dy] },
                                  "pattern_open": share(refSrgb), "pattern_open_light": share(refD)]
        // The row's sRGB levels on the pattern's grid, for a comparison of two captures (flicker.py)
        if ["black", "white"].contains(color) { row["profile"] = profile.map { Double($0) } }
        rows.append(row)
        rowText.append(String(format: "%@ %.0f: %.0f%% open (gap %.0f%%), linear %.0f%%", color, size, 100 * open, 100 * median, 100 * openLight))
    }
    let plain = rows.filter { ["black", "white"].contains($0["color"] as! String) }.sorted { ($0["size"] as! Double) < ($1["size"] as! Double) }
    let smallest = plain.indices.first { i in plain[i...].allSatisfy { ($0["open"] as! Double) >= 0.9 } }.map { plain[$0]["size"] as! Double }
    out["rows"] = rows
    out["smallest_apart"] = smallest ?? NSNull()
    results[polarity] = out
    lines.append("\(polarity): ink \(Int(ink)), paper \(Int(paper)); " + gratingText.joined(separator: ", "))
    lines.append("  letters apart from " + (smallest.map { String(format: "%.0f pt", $0) } ?? "no size") + "; " + rowText.joined(separator: "; "))
}
print(lines.joined(separator: "\n"))
if let jsonOut {
    let data = try JSONSerialization.data(withJSONObject: results, options: [.prettyPrinted, .sortedKeys])
    try data.write(to: URL(fileURLWithPath: jsonOut))
}
