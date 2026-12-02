# Properties docker

The Properties docker shows the selected objects' settings in sections,
each with a header bar that opens and closes it: Outline, Fill,
Transparency, the object's own sections, FX and Summary. A text's Character,
Paragraph and, for framed text, Frame controls come first, so the font
and size are visible without scrolling (#4658). Closed sections are remembered.
`mixed-selection.md` says how values that differ between the selected
objects are shown; `outline-pen.md`, `gradient-fill.md`,
`vector-pattern-fill.md` and `transparency.md` have the sections'
controls.

## The buttons at the top (#2200)

A row of buttons at the top has one button per section the selection
has, lit while its section is open. The buttons stay above the scrolling settings.

- A click on a button shows its section alone: every other section is
  closed and only its header bar remains, so the docker's content is
  what was picked at the top and there is nothing to scroll past. The
  sections of other kinds of object are closed too (Character while a
  rectangle is selected), so the docker keeps the section picked when it applies to the selection.
  Switching to a selection without an open category opens Outline. Text opens Character.
- A click on the button of the only open section opens all of them
  again.
- Ctrl+click or Shift+click opens or closes the section beside the
  others, as a click on its header bar does. Before #2200 a plain click
  did this, and the docker was always the whole list of sections.
- The tip of a button has the section's name and these clicks
  (`docker.section_pick_hint`).

`ui::dockers::pick_section`; test
`a_section_button_shows_its_section_alone`.

## Groups in the Outline section (#2573)

With no selection, the Outline section's settings come in titled groups, each with its
title in bold in the full text colour and a light rule to the right
edge, a little space above: Appearance (paint, Hairline, width), Caps
and corners, Arrowheads, Line style (dash patterns, Align dashes, Edit
Line Style), Position and behavior (Outside, Center, Inside, Behind
fill, Scale with object), and, with objects selected, Opacity and
printing (object opacity, other outlines, Overprint outline, Outline
Pen...). Advanced stays a header that opens. An open section's header
bar has the accent down its left edge, so sections stand apart from
the groups inside them (`group_heading`, `section_header`; test
`every_outline_option_is_in_the_properties_docker`).

For selected objects in the standard layout, the paint icons start the
section. Complex paints open their own editor without displacing the line
controls. Open paths have independent arrowhead pickers and editor buttons.
Closed contours offer placement relative to the filled area. The dash
sample opens a list, with Edit Line Style next to it. Nib settings, object
opacity and overprint are visible without a separate Advanced section.
An outline-only opacity leaves whole-object opacity unchanged. When a
different transparency mask already occupies that effect, use the
Transparency section to edit the mask.

## Fill and Outline (#1200)

Besides the editors described in `gradient-fill.md` and `outline-pen.md`,
the Fill section ends with Overprint fill and Edit Fill..., the Outline
section with Overprint outline and Outline Pen...; the checkboxes read
all, none or mixed over the painted objects of the selection and set them
all (`overprint_state`, `App::set_overprint`, test
`overprint_is_set_from_the_docker`).

## Text in the Properties docker (#4097)

The Character section of a text selection is a continuous inspector.
The font, size, tracking, quick color and character actions come first,
followed by paint, paragraph settings and the OpenType buttons. The
paragraph tab still takes the user straight to the paragraph controls.
Tab stops, alternate typefaces and font axes are in the expanded details.

The character fill, character background and glyph outline each have a
color swatch and an independent opacity field. An empty field indicates
mixed values across the selected text. Changing opacity preserves the
paint and the object's overall opacity. Framed text has a separate frame
outline with its own color and opacity.


## Summary (#1202)

Figures about the selection, read-only, in the drawing's units and ruler
coordinates:

- Selection: how many objects are selected.
- Layer: the names of the layers holding them, each once (an object
  inside a group or a clip frame counts for its layer).
- Type: the kinds of the objects, each once.
- Selection dimension: width x height of the selection's bounds.
- Selection centre: the middle of those bounds.
- Rotation centre: where the centre of rotation was moved to in rotate
  mode, else the selection's middle (`App::rotation_center`).
- One line per object: kind, id and name.

Then two controls that act on the selection:

- Wrap paragraph text: None or one of the wrap styles (Contour or Square,
  text on the left, on the right, on both sides, above and below); picking
  a style turns wrapping on; the text wrap offset below is enabled while a
  style is on. The same settings as the property bar's Wrap Paragraph
  Text button and the context menu (`text-wrap.md`).
- Lock Object: locks the selected objects (Object > Lock Object); they
  leave the selection, and Object > Unlock All Objects frees them.

## Checks

- Given a selected 50 x 30 mm rectangle at (10, 10), then the Summary
  reports 1 object, 1 layer, its kind, 50 x 30 and the centre (35, 25)
  in ruler coordinates, with the rotation centre at the same point; with
  an ellipse added to the selection, 2 objects, 1 layer and 2 kinds; with
  nothing selected, no figures (test
  `the_summary_section_describes_the_selection`).
