// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

import AppKit
import Foundation
import XCTest

final class ChooserSmoke: XCTestCase {
    @MainActor
    func testPackagedHelpLaunchesIndependently() throws {
        continueAfterFailure = false
        let path = try XCTUnwrap(ProcessInfo.processInfo.environment["TORRPLAY_SMOKE_APP"])
        let bundle = URL(fileURLWithPath: path, isDirectory: true)
        let app = XCUIApplication(url: bundle)
        let helpBundle = bundle.appendingPathComponent("Contents/Helpers/TorrPlay Help.app")
        let help = XCUIApplication(url: helpBundle)
        XCTAssertEqual(app.state, .notRunning)
        defer {
            if help.state != .notRunning { help.terminate() }
        }

        let launcher = Process()
        launcher.executableURL = bundle.appendingPathComponent("Contents/MacOS/torrplay-desktop")
        launcher.arguments = ["--offline-help"]
        let exited = expectation(description: "The Help launcher exited")
        launcher.terminationHandler = { _ in exited.fulfill() }
        try launcher.run()
        defer {
            if launcher.isRunning { launcher.terminate() }
        }
        let result = XCTWaiter.wait(for: [exited], timeout: 15)
        XCTAssertEqual(result, .completed)
        guard result == .completed else { return }
        XCTAssertEqual(launcher.terminationStatus, 0)

        let searchLabels = ["Find in Help", "Найти в справке"]
        let search = help.webViews.firstMatch.descendants(matching: .any)
            .matching(NSPredicate(format: "label IN %@", argumentArray: [searchLabels])).firstMatch
        XCTAssertTrue(search.waitForExistence(timeout: 25),
                      "The CLI-launched viewer did not render Help search: \(help.debugDescription)")
        let expectedPath = helpBundle.resolvingSymlinksInPath().path
        let viewers = NSRunningApplication.runningApplications(withBundleIdentifier: "org.torrplay.desktop.help")
        XCTAssertTrue(viewers.contains { $0.bundleURL?.resolvingSymlinksInPath().path == expectedPath })
        XCTAssertEqual(app.state, .notRunning)
        help.terminate()

        help.launch()
        XCTAssertTrue(search.waitForExistence(timeout: 25),
                      "The relaunched viewer did not render Help search: \(help.debugDescription)")
        XCTAssertEqual(app.state, .notRunning)
    }

    @MainActor
    func testLaunchesBundledTorrPlayerFromChooser() throws {
        continueAfterFailure = false
        let path = try XCTUnwrap(ProcessInfo.processInfo.environment["TORRPLAY_SMOKE_APP"])
        let bundle = URL(fileURLWithPath: path, isDirectory: true)
        let app = XCUIApplication(url: bundle)
        let player = XCUIApplication(url: bundle.appendingPathComponent("Contents/Helpers/TorrPlayer.app"))
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        // XCTest can abort the method on a failed assertion without running defer.
        // The independent Help test needs a stopped main app even in that case.
        addTeardownBlock {
            await MainActor.run {
                if player.state != .notRunning { player.terminate() }
                if app.state != .notRunning { app.terminate() }
                try? FileManager.default.removeItem(at: directory)
            }
        }

        let fixture = directory.appendingPathComponent("chooser.torrent")
        let name = "Chooser Smoke.webm"
        // This test exercises handoff before download. The fixture playback smoke
        // separately verifies that the same bundled executable can render video.
        let tracker = "http://127.0.0.1:1/announce"
        let metainfo = "d8:announce\(tracker.utf8.count):\(tracker)4:infod6:lengthi16384e4:name\(name.utf8.count):\(name)"
            + "12:piece lengthi16384e6:pieces20:012345678901234567897:privatei1eee"
        try Data(metainfo.utf8).write(to: fixture)
        app.launchArguments = ["--data-dir", directory.appendingPathComponent("data").path,
                               "--listen", "127.0.0.1:18643", "--peer-port", "0",
                               "--no-dht", fixture.path]
        app.launchEnvironment = ["LC_ALL": "en_US.UTF-8", "HOME": directory.path]
        app.launch()

        let add = app.buttons["Add to library"].firstMatch
        XCTAssertTrue(add.waitForExistence(timeout: 45), app.debugDescription)
        add.click()
        let chooser = app.buttons["Built-in player"].firstMatch
        XCTAssertTrue(chooser.waitForExistence(timeout: 20), app.debugDescription)
        chooser.click()
        let option = app.buttons["TorrPlayer"].firstMatch
        XCTAssertTrue(option.waitForExistence(timeout: 10), app.debugDescription)
        option.click()
        // The open menu and the selected trigger both expose “TorrPlayer”.
        // Wait for the old trigger to disappear before locating the Play link.
        XCTAssertTrue(chooser.waitForNonExistence(timeout: 10), app.debugDescription)
        XCTAssertTrue(app.buttons["TorrPlayer"].firstMatch.waitForExistence(timeout: 10), app.debugDescription)
        let play = app.links["Play"].firstMatch
        XCTAssertTrue(play.waitForExistence(timeout: 10), app.debugDescription)
        XCTAssertEqual(player.state, .notRunning)
        // External launches require transient WebKit user activation. Target
        // the center of the link explicitly with the mouse.
        play.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).click()
        let skip = app.buttons["Play now"].firstMatch
        XCTAssertTrue(skip.waitForExistence(timeout: 15), app.debugDescription)
        skip.click()

        XCTAssertTrue(player.windows.firstMatch.waitForExistence(timeout: 25),
                      "TorrPlayer did not open a window from the desktop chooser: \(player.debugDescription)")
    }
}
