//
//  ASSCanvas.swift
//  ASSRenderer
//
//  The size libass draws a track at, kept while lines are on screen. A new frame size makes libass forget where each line
//  stood (`ass_reconfigure` bumps `render_id`, `get_render_priv` clears each event's place) and place every line on screen again
//  in file order, so two stacked lines could swap when a phone was turned, a window resized or Fit changed to Fill. While lines
//  show, the picture drawn at the old size is scaled down to the view instead, unless the picture's shape changed or it grew; once the screen is clear the size follows the view
//  again, where a new size moves nothing (docs/ass-subtitles.md, "How it is built").
//

import CoreGraphics

public struct ASSCanvas: Equatable {
    public private(set) var size: CGSize = .zero

    public init() {}

    /// The size to draw at now: `view`, the picture's pixels; `screen`, the screen's; `showing`, whether lines are on screen.
    public mutating func update(view: CGSize, screen: CGSize, showing: Bool) -> CGSize {
        // Kept only where scaling stays sharp and true: the same shape (Stretch would stretch the lines) and no larger (Fill
        // would blur them, for a whole song).
        let keeps = size.width >= 1 && size.height >= 1 && view.height >= 1
            && abs(view.width / view.height - size.width / size.height) <= 0.01 * size.width / size.height
            && view.width <= size.width * 1.01 && view.height <= size.height * 1.01
        if !showing || !keeps { size = ASSTrackRenderer.canvas(view: view, screen: screen) }
        return size
    }
}
