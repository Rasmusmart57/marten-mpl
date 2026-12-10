import XCTest
import CoreGraphics
@testable import ASSRenderer

final class ASSTrackRendererTests: XCTestCase {
    /// A header as Matroska carries it: no [Events] section and a NUL at the end.
    private let header = """
    [Script Info]
    ScriptType: v4.00+
    PlayResX: 1920
    PlayResY: 1080

    [V4+ Styles]
    Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
    Style: Default,Helvetica,60,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,3,0,2,20,20,40,1
    \0
    """

    private func renderer(width: CGFloat = 1920, height: CGFloat = 1080) throws -> ASSTrackRenderer {
        let renderer = try XCTUnwrap(ASSTrackRenderer(header: header))
        renderer.setFrame(pixels: CGSize(width: width, height: height), video: CGSize(width: 1920, height: 1080), fontScale: 1)
        return renderer
    }

    func testAPositionedSignIsDrawnWhereTheScriptPutsIt() throws {
        let track = try renderer()
        // The column of letters in a report came from lines like this one: each its own place.
        track.add(rawEventText: #"0,0,Default,,0,0,0,,{\an7\pos(100,100)}A"#, start: 1, end: 3)
        track.add(rawEventText: #"1,0,Default,,0,0,0,,{\an7\pos(1500,800)}B"#, start: 1, end: 3)
        let picture = try XCTUnwrap(track.render(at: 2).picture)
        XCTAssertLessThan(picture.frame.minX, 200)
        XCTAssertLessThan(picture.frame.minY, 200)
        XCTAssertGreaterThan(picture.frame.maxX, 1500)
        XCTAssertGreaterThan(picture.frame.maxY, 800)
    }

    func testNothingShowsOutsideAnEventsTime() throws {
        let track = try renderer()
        track.add(rawEventText: "0,0,Default,,0,0,0,,Hello", start: 1, end: 2)
        XCTAssertNil(track.render(at: 0.5).picture)
        XCTAssertNotNil(track.render(at: 1.5).picture)
        XCTAssertNil(track.render(at: 2.5).picture)
    }

    /// The player hands the same event over again after a seek, and files set ReadOrder to 0 on every line: neither may lose or
    /// double an event.
    func testTheSameEventTwiceIsKeptOnceAndReadOrderIsNotTheKey() throws {
        let track = try renderer()
        track.add(rawEventText: "0,0,Default,,0,0,0,,One", start: 1, end: 2)
        track.add(rawEventText: "0,0,Default,,0,0,0,,One", start: 1, end: 2)
        track.add(rawEventText: "0,0,Default,,0,0,0,,Two", start: 3, end: 4)
        XCTAssertEqual(track.eventCount, 2)
    }

    func testAnUnchangedMomentSaysSo() throws {
        let track = try renderer()
        track.add(rawEventText: "0,0,Default,,0,0,0,,Still", start: 0, end: 10)
        XCTAssertTrue(track.render(at: 1).changed)
        XCTAssertFalse(track.render(at: 1.04).changed)
    }

    /// The person's size reaches dialogue and leaves a positioned sign as written (mpv's `--sub-scale-signs=no`).
    func testTheSizeSettingScalesDialogueAndNotSigns() throws {
        func width(of line: String, scale: Double) throws -> CGFloat {
            let track = try XCTUnwrap(ASSTrackRenderer(header: header))
            track.setFrame(pixels: CGSize(width: 1920, height: 1080), video: CGSize(width: 1920, height: 1080), fontScale: scale)
            track.add(rawEventText: line, start: 0, end: 5)
            return try XCTUnwrap(track.render(at: 1).picture).frame.width
        }
        let dialogue = "0,0,Default,,0,0,0,,Dialogue line"
        XCTAssertGreaterThan(try width(of: dialogue, scale: 1.5), try width(of: dialogue, scale: 1) * 1.3)
        let sign = #"0,0,Default,,0,0,0,,{\pos(960,300)}Sign"#
        XCTAssertEqual(try width(of: sign, scale: 1.5), try width(of: sign, scale: 1), accuracy: 2)
    }

    func testThePictureFollowsTheFrameSize() throws {
        let track = try renderer(width: 960, height: 540)
        track.add(rawEventText: #"0,0,Default,,0,0,0,,{\an7\pos(1800,1000)}Z"#, start: 0, end: 5)
        let picture = try XCTUnwrap(track.render(at: 1).picture)
        XCTAssertGreaterThan(picture.frame.minX, 850)
        XCTAssertLessThanOrEqual(picture.frame.maxX, 960)
    }

    /// The picture has the text in it: white letters on a clear ground. Every picture was clear until 2026-11-04 (an operator
    /// precedence slip in the blending), which the tests on placement alone did not see.
    func testThePictureHoldsTheLettersInTheirColour() throws {
        let track = try renderer()
        track.add(rawEventText: "0,0,Default,,0,0,0,,{\\bord0\\shad0}Hello", start: 0, end: 5)
        let picture = try XCTUnwrap(track.render(at: 1).picture)
        let data = try XCTUnwrap(picture.image.dataProvider?.data) as Data
        var opaque = 0, white = 0
        for index in stride(from: 0, to: data.count, by: 4) where data[index + 3] == 255 {
            opaque += 1
            if data[index] == 255, data[index + 1] == 255, data[index + 2] == 255 { white += 1 }
        }
        XCTAssertGreaterThan(opaque, 100)
        XCTAssertEqual(white, opaque, "a fully covered pixel of white text is white")
        XCTAssertEqual(ASSTrackRenderer.dividedBy255(255 * 255), 255)
        XCTAssertEqual(ASSTrackRenderer.dividedBy255(128 * 255), 128)
        XCTAssertEqual(ASSTrackRenderer.dividedBy255(0), 0)
    }


    /// Turning the phone with lines on screen must not change libass's frame size: a new size places every line on screen again
    /// in file order, and two stacked lines swapped places (a user's anime OP on the iPhone).
    func testTurningAPhoneWithLinesShowingKeepsTheSize() {
        let screen = CGSize(width: 1179, height: 2556)
        var canvas = ASSCanvas()
        let portrait = canvas.update(view: CGSize(width: 1179, height: 663), screen: screen, showing: false)
        XCTAssertEqual(portrait, CGSize(width: 2097, height: 1179))
        XCTAssertEqual(canvas.update(view: CGSize(width: 2096, height: 1179), screen: screen, showing: true), portrait)
        XCTAssertEqual(canvas.update(view: CGSize(width: 1179, height: 663), screen: screen, showing: true), portrait)
    }

    /// A picture that grows (Fit to Fill) is drawn again at its size, never blown up soft; one that shrinks keeps the size.
    func testAGrowingPictureIsDrawnAgainAndAShrinkingOneKeepsTheSize() {
        let screen = CGSize(width: 1179, height: 2556)
        var canvas = ASSCanvas()
        let fit = canvas.update(view: CGSize(width: 2096, height: 1179), screen: screen, showing: false)
        XCTAssertEqual(fit, CGSize(width: 2096, height: 1179))
        let fill = CGSize(width: 2556, height: 1438)
        XCTAssertEqual(canvas.update(view: fill, screen: screen, showing: true), fill)
        XCTAssertEqual(canvas.update(view: CGSize(width: 2096, height: 1179), screen: screen, showing: true), fill)
    }

    /// A Stretch picture turned with lines on screen changes shape: drawn again, never stretched.
    func testANewShapeIsDrawnAgainEvenWithLinesShowing() {
        let screen = CGSize(width: 1179, height: 2556)
        var canvas = ASSCanvas()
        _ = canvas.update(view: CGSize(width: 2556, height: 1179), screen: screen, showing: false)
        XCTAssertEqual(canvas.update(view: CGSize(width: 1179, height: 2556), screen: screen, showing: true),
                       CGSize(width: 1179, height: 2556))
    }

    /// A picture that fills the screen is drawn at its own size, never scaled by a fraction of a percent (softer lines).
    func testAPictureFillingTheScreenIsDrawnAtItsOwnSize() {
        for (view, screen) in [(CGSize(width: 3840, height: 2160), CGSize(width: 3840, height: 2160)),
                               (CGSize(width: 2096, height: 1179), CGSize(width: 1179, height: 2556)),
                               (CGSize(width: 3024, height: 1701), CGSize(width: 3024, height: 1964)),
                               (CGSize(width: 2360, height: 1328), CGSize(width: 1640, height: 2360)),
                               (CGSize(width: 2556, height: 1179), CGSize(width: 1179, height: 2556))] {
            XCTAssertEqual(ASSTrackRenderer.canvas(view: view, screen: screen), view)
        }
    }

    func testAMacWindowIsDrawnAtTheFullScreenSize() {
        XCTAssertEqual(ASSTrackRenderer.canvas(view: CGSize(width: 1600, height: 900), screen: CGSize(width: 3024, height: 1964)),
                       CGSize(width: 3024, height: 1701))
    }

    func testAPictureZoomedPastTheScreenIsDrawnAtItsOwnSize() {
        let zoomed = CGSize(width: 3492, height: 1964)
        XCTAssertEqual(ASSTrackRenderer.canvas(view: zoomed, screen: CGSize(width: 3024, height: 1964)), zoomed)
    }

    func testAPictureOnTheCanvasIsScaledToTheView() throws {
        let track = try renderer(width: 2096, height: 1179)
        track.add(rawEventText: #"0,0,Default,,0,0,0,,{\an7\pos(960,540)}A"#, start: 1, end: 3)
        let picture = try XCTUnwrap(track.render(at: 2).picture)
        let canvas = CGSize(width: 2096, height: 1179), view = CGSize(width: 393, height: 221)
        let placed = picture.frame(drawnOn: canvas, shownIn: view)
        XCTAssertEqual(placed.minX / view.width, picture.frame.minX / canvas.width, accuracy: 0.0001)
        XCTAssertEqual(placed.minY / view.height, picture.frame.minY / canvas.height, accuracy: 0.0001)
        XCTAssertEqual(placed.width / view.width, picture.frame.width / canvas.width, accuracy: 0.0001)
    }
}
