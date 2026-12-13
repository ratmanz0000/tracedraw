const TraceDrawPlugin = {
  name: "Reference points",
  panel: {
    title: "Reference points",
    controls: [
      { type: "button", id: "start", label: "Pick three points",
        run() { return { canvasTool: 0, panel: { points: [], state: "Pick point 1" } }; } },
      { type: "button", id: "cancel", label: "Cancel",
        run() { return { canvasTool: null, panel: { points: [], state: "Idle" } }; } },
      { type: "text", id: "state", label: "Status", value: "Idle" },
      { type: "table", id: "points", label: "Points",
        columns: [{ title: "Point" }, { title: "X (mm)" }, { title: "Y (mm)" }] }
    ]
  },
  canvasTools: [{
    name: "Pick reference points",
    pointerLabel: "X {x} mm, Y {y} mm",
    onClick(event) {
      const rows = [...event.points, event].map(
        (point, index) => [String(index + 1), point.x.toFixed(2), point.y.toFixed(2)]
      );
      const complete = rows.length === 3;
      return { marker: String(rows.length), complete, panel: {
        points: rows, state: complete ? "Complete" : "Pick point " + (rows.length + 1)
      }};
    }
  }]
};
