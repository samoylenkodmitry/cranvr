// Shows a picture on one display of this Mac, one pixel of the picture to one pixel of the display, until
// the process ends. The window takes no focus and leaves the other displays alone. A test shows the
// sharpness pattern (pattern.swift) this way on a virtual display that only the headset sees.
//
// When the picture is smaller than the display (such as a 1600 x 1000 window pattern), show.swift puts a
// plain mid-grey backdrop window across the display and centers the picture in a smaller normal-level window
// ("cranvr-pattern") in front of it, so lifted-window tests can lift the window and reject the backdrop.
//
// Usage: swift scripts/sharpness/show.swift PICTURE DISPLAY_ID [busy] [control]
//   busy     a square moves in the top left corner 30 times a second, so the display changes as a busy
//            desktop does and the stream carries 30 pictures a second (for a measure of the costs)
//   control  reads stdin lines `move X Y W H` (display-local points, y down) and `close` to move,
//            resize or close the picture window live during a test
import AppKit

let args = CommandLine.arguments
guard (3...5).contains(args.count), let id = UInt32(args[2]),
      let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: args[1]) as CFURL, nil),
      let image = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
    print("usage: swift scripts/sharpness/show.swift PICTURE DISPLAY_ID [busy] [control]")
    exit(2)
}
let flags = Set(args.dropFirst(3))
let app = NSApplication.shared
// No Dock icon and no menu bar: the window must not take the user's focus
app.setActivationPolicy(.accessory)
guard let screen = NSScreen.screens.first(where: { ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == id }) else {
    print("no display \(id)")
    exit(1)
}
let scale = screen.backingScaleFactor
let pixels = (Int(screen.frame.width * scale), Int(screen.frame.height * scale))
guard image.width <= pixels.0 && image.height <= pixels.1 else {
    print("display \(id) has \(pixels.0) x \(pixels.1) pixels, the picture \(image.width) x \(image.height)")
    exit(1)
}
let isWindow = pixels != (image.width, image.height)
var backdrop: NSWindow? = nil
let winFrame: NSRect
if isWindow {
    let bg = NSWindow(contentRect: screen.frame, styleMask: .borderless, backing: .buffered, defer: false, screen: screen)
    bg.title = "cranvr-backdrop"
    bg.setFrame(screen.frame, display: false)
    let bgView = NSView(frame: NSRect(origin: .zero, size: screen.frame.size))
    bgView.wantsLayer = true
    bgView.layer?.backgroundColor = CGColor(srgbRed: 0.5, green: 0.5, blue: 0.5, alpha: 1)
    bg.contentView = bgView
    bg.orderFrontRegardless()
    backdrop = bg
    let w = CGFloat(image.width) / scale
    let h = CGFloat(image.height) / scale
    winFrame = NSRect(x: screen.frame.minX + (screen.frame.width - w) / 2,
                      y: screen.frame.minY + (screen.frame.height - h) / 2,
                      width: w, height: h)
} else {
    winFrame = screen.frame
}
let window = NSWindow(contentRect: winFrame, styleMask: .borderless, backing: .buffered, defer: false, screen: screen)
window.title = "cranvr-pattern"
window.setFrame(winFrame, display: false)
let view = NSView(frame: NSRect(origin: .zero, size: winFrame.size))
view.wantsLayer = true
view.layer?.contents = image
view.layer?.contentsScale = scale
view.layer?.contentsGravity = .resize
view.layer?.magnificationFilter = .nearest
view.layer?.minificationFilter = .nearest
window.contentView = view
if flags.contains("busy") {
    let square = CALayer()
    square.backgroundColor = CGColor(gray: 1, alpha: 1)
    square.frame = CGRect(x: 0, y: max(0, winFrame.height - 60), width: 32, height: 32)
    view.layer?.addSublayer(square)
    var step = 0
    let timer = Timer(timeInterval: 1.0 / 30.0, repeats: true) { _ in
        step = (step + 1) % 30
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        square.frame.origin.x = CGFloat(step * 10)
        CATransaction.commit()
    }
    RunLoop.main.add(timer, forMode: .common)
}
window.orderFrontRegardless()
if isWindow {
    print("showing window \(image.width) x \(image.height) on display \(id) (backdrop \(pixels.0) x \(pixels.1))")
} else {
    print("showing \(image.width) x \(image.height) on display \(id)")
}
fflush(stdout)
if flags.contains("control") {
    DispatchQueue.global(qos: .userInitiated).async {
        while let line = readLine() {
            let parts = line.split(separator: " ")
            if parts.first == "move", parts.count == 5,
               let x = Double(parts[1]), let y = Double(parts[2]),
               let w = Double(parts[3]), let h = Double(parts[4]) {
                let next = NSRect(x: screen.frame.minX + x, y: screen.frame.maxY - y - h, width: w, height: h)
                DispatchQueue.main.async {
                    window.setFrame(next, display: true)
                    view.frame = NSRect(origin: .zero, size: next.size)
                    print("moved window to \(Int(x)) \(Int(y)) \(Int(w)) \(Int(h))")
                    fflush(stdout)
                }
            } else if parts.first == "close" {
                DispatchQueue.main.async {
                    window.orderOut(nil)
                    window.close()
                    print("closed window")
                    fflush(stdout)
                }
            }
        }
    }
}
_ = backdrop
signal(SIGTERM) { _ in exit(0) }
app.run()
