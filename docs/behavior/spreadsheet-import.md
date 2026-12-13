# Spreadsheets as tables

File > Open and File > Import read spreadsheets into live tables whose
cells stay editable text, to lay out and print the data (#1564): an Excel
workbook's first sheet (`.xlsx`, read as Print Merge reads it: shared
strings, inline strings and numbers as stored), or a CSV file (comma,
semicolon or tab, whichever the first line has most of; any encoding
the text import reads) or TSV file. Both dialogs list them under
Spreadsheets, and dropping one on the window opens or imports it as the
other formats do. Trailing empty rows are left out; an empty sheet is
an error on the status line.

Each sheet row is a table row and each cell a table cell, in Arial: the
first row bold, cells that read as numbers (digits with signs,
separators, a decimal point, currency or percent) aligned right, the
rest left. Columns start 8 mm wide and grow to their widest text; rows
are 1.5 lines of the text high; hairline black borders, 0.8 mm cell
margins.

## Open

A new drawing named after the file, not tied to it (Save asks where, so
the sheet is never overwritten). A4 pages, 10 mm margins: portrait when
the table fits across, else landscape, and when it is still wider the
text shrinks (whole points, not under 6 pt) so it fits. The rows run
over as many pages as they need, one table per page at the top left
margin, the first row repeated at the top of each.

## Import

The whole sheet as one table, 10 pt, at the top left margin of the
page (or centred in the view, as Options > File Formats sets for every
import), selected, one undo step.

## Embed a workbook on the canvas

Object > Insert Object > Embed File shows the first worksheet of an XLSX
as a table centred in the view. The preview covers A1:AF128 at most,
trimming trailing blank rows and columns. It uses the normal table import
layout and cached values. Unsupported number formats show stored numbers.
It does not recalculate formulas or reproduce workbook styles.
An empty or unreadable preview uses the file name box.

The complete workbook stays attached to the group in the drawing.
On desktop, double-click the group to open the workbook. Saving in the
external editor updates the table preview and attachment together.
Use Recover Editable Table to select a different sheet or range.

## Recover a table from an embedded workbook

When a `.cdr` object contains a recognised `.xlsx` workbook, TraceDraw
keeps the original workbook with the object's saved preview. A workbook
without a readable preview is shown as a box. In a metafile preview,
question marks can be restored when an unambiguous workbook value
matches the rest of the text.

Options > File Formats can open embedded XLSX files in `.cdr` drawings
as editable tables. This option is off by default. When enabled it uses
the first worksheet, places the resulting table at the attachment's
preview, and keeps the original workbook with the table. An unreadable
workbook keeps its original preview.

Select the object, then choose **Object > Insert Object > Recover
Editable Table...**. Choose the sheet when there is more than one and
enter an explicit cell range, such as `A1:D7`. TraceDraw replaces the
preview with a table of the stored cell values, including empty cells
within the range. It does not import the preview's formatting. The
workbook stays attached in the TraceDraw document (`.tdraw`), and Undo
restores the preview in one step.
Cancelling or entering an invalid range leaves the preview untouched.
General numbers and integer zero padding are supported. A selected cell
whose number format cannot be recovered leaves the preview unchanged.
This is an import feature. Saving a `.cdr` does not write a spreadsheet
OLE object.

## Checks

`spreadsheet_import::tests`: CSV and TSV rows with their first row,
empty and broken files refused; a bold first row and numbers to the
right; a 150-row sheet over several portrait pages with the first row on
each and every row once; a 30-column sheet on landscape pages with
smaller text; opening a CSV leaves the drawing untied to it, and
importing it adds one selected 3 x 2 table.

`spreadsheet_import::tests::embedded_workbooks_keep_their_attachment_and_placement_when_opened_as_tables`:
automatic conversion keeps the workbook, shape ID and transform. A broken
workbook keeps its preview.

`embedded_spreadsheet::tests`: an explicit range replaces the preview
and keeps the attached workbook, including empty cells at the edge of
the range. An invalid range leaves the preview in place. Undo restores
the preview.
