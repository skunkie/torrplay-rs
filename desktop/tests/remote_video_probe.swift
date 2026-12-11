// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import AppKit
import CoreGraphics
import Foundation

guard (2...4).contains(CommandLine.arguments.count),
    let ownerPID = pid_t(CommandLine.arguments[1]), ownerPID > 0
else { exit(1) }

let windows = CGWindowListCopyWindowInfo(
    [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID
) as? [[String: Any]] ?? []

guard let window = windows.first(where: {
    ($0[kCGWindowOwnerPID as String] as? Int) == Int(ownerPID) &&
        (($0[kCGWindowName as String] as? String) == "TorrPlayer" ||
            ($0[kCGWindowOwnerName as String] as? String)?.lowercased() == "torrplayer")
}), let id = window[kCGWindowNumber as String] as? Int
else { exit(2) }

if CommandLine.arguments.count == 2 { exit(0) }
if CommandLine.arguments.count == 4 {
    let episodeKeys: [String: CGKeyCode] = ["n": 45, "p": 35] // ANSI N and P
    guard CommandLine.arguments[2] == "--switch",
        let keyCode = episodeKeys[CommandLine.arguments[3]],
        let down = CGEvent(keyboardEventSource: nil, virtualKey: keyCode, keyDown: true),
        let up = CGEvent(keyboardEventSource: nil, virtualKey: keyCode, keyDown: false)
    else { exit(1) }
    guard CGPreflightPostEventAccess() else {
        FileHandle.standardError.write(Data("Allow Accessibility access for the native smoke test launcher.\n".utf8))
        exit(4)
    }
    down.flags = []
    up.flags = []
    down.postToPid(ownerPID)
    up.postToPid(ownerPID)
    exit(0)
}
let path = CommandLine.arguments[2]
let capture = Process()
capture.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
capture.arguments = ["-x", "-o", "-l", String(id), path]
try capture.run()
capture.waitUntilExit()
guard capture.terminationStatus == 0,
    let data = try? Data(contentsOf: URL(fileURLWithPath: path)),
    let image = NSBitmapImageRep(data: data),
    let rgb = image.colorAt(x: image.pixelsWide * 3 / 10, y: image.pixelsHigh * 3 / 10)?
        .usingColorSpace(.deviceRGB)
else { exit(3) }

print("\(Int(rgb.redComponent * 255)) \(Int(rgb.greenComponent * 255)) \(Int(rgb.blueComponent * 255))")
