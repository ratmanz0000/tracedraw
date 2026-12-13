// Neutral #5069 example. Requires the plugin panel host.
const TraceDrawPlugin = {
  name: "Marks",
  panel: {
    title: "Marks",
    controls: [
      { type: "label", text: "Choose a row or enter a new mark." },
      { type: "text", id: "name", label: "Name", value: "Mark" },
      { type: "number", id: "x", label: "X (mm)", value: 40 },
      { type: "number", id: "y", label: "Y (mm)", value: 40 },
      { type: "toggle", id: "large", label: "Large mark", value: false },
      { type: "choice", id: "mode", label: "Write mode", options: ["Append", "Replace selected"] },
      {
        type: "table", id: "marks", label: "Marks",
        columns: [
          { title: "Name", editable: true },
          { title: "X (mm)", editable: true },
          { title: "Y (mm)", editable: true },
        ],
        rows: [["Example", "25", "25"]],
      },
      {
        type: "button", id: "save", label: "Save to table",
        run(values) {
          const {rows, selected} = values.marks;
          const row = [values.name, String(values.x), String(values.y)];
          if (values.mode === 1 && selected !== null) rows[selected] = row;
          else rows.push(row);
          return {marks: rows};
        },
      },
      {
        type: "button", id: "delete", label: "Delete selected row",
        run(values) {
          const {rows, selected} = values.marks;
          if (selected === null) return;
          rows.splice(selected, 1);
          return {marks: rows};
        },
      },
      {
        type: "button", id: "place", label: "Place on canvas",
        run(values) {
          const {rows, selected} = values.marks;
          const [, sx, sy] = selected === null ? ["", values.x, values.y] : rows[selected];
          const x = Number(sx);
          const y = Number(sy);
          if (!Number.isFinite(x) || !Number.isFinite(y)) throw new Error("Invalid coordinates.");
          const size = values.large ? 4 : 2;
          ActiveLayer.CreateRectangle(x, y, size, size);
        },
      },
    ],
  },
};
