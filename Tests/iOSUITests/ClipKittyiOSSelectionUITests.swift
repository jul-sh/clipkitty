import XCTest

/// History interactions using an isolated copy of the sample database.
final class ClipKittyiOSSelectionUITests: XCTestCase {
    private var app: XCUIApplication!
    private var databaseDirectory: URL!

    override func setUpWithError() throws {
        continueAfterFailure = false
        databaseDirectory = try makeTestDatabaseDirectory()

        app = XCUIApplication()
        app.launchEnvironment["CLIPKITTY_SCREENSHOT_DB"] = databaseDirectory
            .appendingPathComponent("history.sqlite").path
        app.launchArguments += [
            "-AppleLanguages", "(en)",
            "-AppleLocale", "en_US",
            "-iOSAutoAddFromClipboard", "NO",
            "-iOSSyncEnabled", "NO",
            "-iOSGenerateLinkPreviews", "NO",
            "-iOSPermissionHintDismissed", "<true/>",
            "-iOSLastSelectedCategory", "all",
        ]
        app.launch()

        XCTAssertTrue(app.buttons["home.overflowMenuButton"].waitForExistence(timeout: 15))

        // The overflow button itself is never disabled — only its Select
        // menu item is, while the feed still has no rows. Wait for a card to
        // land before opening the menu, or Select can be tapped while still
        // disabled and the tap silently does nothing.
        let firstCard = app.scrollViews.firstMatch.buttons.firstMatch
        XCTAssertTrue(firstCard.waitForExistence(timeout: 15))
    }

    /// Opens the overflow menu and taps its Select item. The menu closes
    /// itself after the tap, matching how the rest of the suite treats
    /// selection entry as a single interaction.
    private func beginSelection() {
        app.buttons["home.overflowMenuButton"].tap()
        let selectItem = app.buttons["home.selectMenuItem"]
        XCTAssertTrue(selectItem.waitForExistence(timeout: 5))
        selectItem.tap()
    }

    override func tearDownWithError() throws {
        app?.terminate()
        app = nil
        if let databaseDirectory {
            try? FileManager.default.removeItem(at: databaseDirectory)
        }
        databaseDirectory = nil
    }

    func testSelectionControlsActions() {
        beginSelection()

        XCTAssertTrue(app.buttons["selection.selectAllButton"].waitForExistence(timeout: 5))
        XCTAssertTrue(app.buttons["selection.doneButton"].exists)
        XCTAssertTrue(app.navigationBars["0 Selected"].exists)

        let firstCard = app.scrollViews.firstMatch.buttons.firstMatch
        XCTAssertTrue(firstCard.waitForExistence(timeout: 5))
        XCTAssertTrue(firstCard.isHittable)
        firstCard.tap()

        XCTAssertTrue(app.navigationBars["1 Selected"].waitForExistence(timeout: 5))
        XCTAssertTrue(firstCard.isSelected)
        XCTAssertTrue(app.buttons["selection.copyButton"].isHittable)
        XCTAssertTrue(app.buttons["selection.deleteButton"].isHittable)

        app.buttons["selection.doneButton"].tap()

        XCTAssertTrue(app.navigationBars["ClipKitty"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.buttons["selection.doneButton"].exists)
    }

    func testClearHistoryUpdatesStorageWithoutReopeningSettings() {
        app.buttons["home.overflowMenuButton"].tap()
        app.buttons["home.settingsMenuItem"].tap()
        let storageLink = app.buttons["settings.storageLink"]
        for _ in 0 ..< 4 where !storageLink.isHittable {
            app.swipeUp()
        }
        storageLink.tap()

        let storageBar = app.descendants(matching: .any).matching(
            NSPredicate(format: "label == %@ AND value ENDSWITH %@", "Storage Limit", "used")
        ).firstMatch
        XCTAssertTrue(storageBar.waitForExistence(timeout: 5))
        let previousValue = storageBar.value as? String
        XCTAssertNotNil(previousValue)
        app.buttons["Clear History"].tap()
        app.buttons["Tap Again to Confirm"].tap()
        let updated = XCTNSPredicateExpectation(
            predicate: NSPredicate { _, _ in
                guard let value = storageBar.value as? String else { return false }
                return value != previousValue
            },
            object: nil
        )
        XCTAssertEqual(XCTWaiter.wait(for: [updated], timeout: 10), .completed)
    }

    private func returnFromHomeScreen() {
        XCUIDevice.shared.press(.home)
        let backgrounded = XCTNSPredicateExpectation(
            predicate: NSPredicate { _, _ in [.runningBackground, .runningBackgroundSuspended].contains(self.app.state) },
            object: nil
        )
        XCTAssertEqual(XCTWaiter.wait(for: [backgrounded], timeout: 10), .completed)
        // The simulator can keep a debugged process running in the background.
        // Give the app's asynchronous store drain time to finish before returning.
        _ = app.wait(for: .runningBackgroundSuspended, timeout: 2)
        app.activate()
    }

    func testReturningFromHomeKeepsNewTextDraft() {
        let editor = app.textViews.firstMatch
        func openComposer() {
            app.buttons["Add new item"].tap()
            let writeText = app.buttons["Write Text"]
            XCTAssertTrue(writeText.waitForExistence(timeout: 5))
            writeText.tap()
            XCTAssertTrue(editor.waitForExistence(timeout: 5))
            XCTAssertFalse(app.buttons["Save"].isEnabled)
        }

        openComposer()
        let draft = "84623759\n56390186"
        editor.tap()
        editor.typeText(draft)
        XCTAssertEqual(editor.value as? String, draft)

        returnFromHomeScreen()

        XCTAssertTrue(app.navigationBars["New Text"].waitForExistence(timeout: 10))
        XCTAssertEqual(editor.value as? String, draft)
        app.buttons["Save"].tap()
        XCTAssertTrue(editor.waitForNonExistence(timeout: 5))
        let savedCard = app.scrollViews.firstMatch.buttons.matching(
            NSPredicate(format: "label CONTAINS %@", "84623759")
        ).firstMatch
        XCTAssertTrue(savedCard.waitForExistence(timeout: 5))

        openComposer()
        editor.tap()
        editor.typeText("123")
        app.buttons["Cancel"].tap()
        XCTAssertTrue(editor.waitForNonExistence(timeout: 5))
        openComposer()
    }

    func testReturningFromHomeKeepsSettingsAndFeedPosition() throws {
        let feed = app.scrollViews.firstMatch
        let firstClip = try XCTUnwrap(firstFullyVisibleClip(in: feed))
        for _ in 0 ..< 2 {
            feed.swipeUp()
        }
        let scrolledClip = try XCTUnwrap(firstFullyVisibleClip(in: feed))
        XCTAssertNotEqual(scrolledClip, firstClip)

        app.buttons["home.overflowMenuButton"].tap()
        app.buttons["home.settingsMenuItem"].tap()
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 5))

        returnFromHomeScreen()

        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))
        app.buttons["Done"].tap()
        let restored = XCTNSPredicateExpectation(
            predicate: NSPredicate { _, _ in
                let clip = feed.buttons[scrolledClip]
                guard clip.exists else { return false }
                let clipFrame = clip.frame
                return !clipFrame.isEmpty
                    && clipFrame.intersection(self.visibleFeedFrame(feed)).height >= clipFrame.height / 2
            },
            object: nil
        )
        if XCTWaiter.wait(for: [restored], timeout: 10) != .completed {
            let clip = feed.buttons[scrolledClip]
            let clipFrame = clip.exists ? clip.frame : .null
            XCTFail("Expected a visible clip after resuming. Clip frame \(clipFrame), feed frame \(visibleFeedFrame(feed)).")
        }
    }

    private func firstFullyVisibleClip(in feed: XCUIElement) -> String? {
        let visibleFrame = visibleFeedFrame(feed)
        return feed.buttons.allElementsBoundByIndex.first { clip in
            visibleFrame.contains(clip.frame)
        }?.label
    }

    private func visibleFeedFrame(_ feed: XCUIElement) -> CGRect {
        let frame = feed.frame
        let top = max(frame.minY, app.navigationBars["ClipKitty"].frame.maxY)
        return CGRect(x: frame.minX, y: top, width: frame.width, height: frame.maxY - top)
    }

    private func makeTestDatabaseDirectory() throws -> URL {
        let projectRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let source = projectRoot.appendingPathComponent("distribution/SyntheticData.sqlite")
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("clipkitty-selection-ui-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try FileManager.default.copyItem(
            at: source,
            to: directory.appendingPathComponent("history.sqlite")
        )
        return directory
    }
}
