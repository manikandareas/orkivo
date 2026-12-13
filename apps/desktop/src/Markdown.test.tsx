import { afterEach, expect, test } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { FilePreview, Markdown, chartSpec } from "./Markdown";

afterEach(cleanup);

test("renders GFM tables with alignment and escaped bars", () => {
  render(<Markdown text={"Intro\n| Name | Qty |\n|:-----|----:|\n| a \\| b | **2** |\n\nAfter"} />);
  expect(screen.getByRole("columnheader", { name: "Name" })).toBeTruthy();
  const cells = screen.getAllByRole("cell");
  expect(cells[0].textContent).toBe("a | b");
  expect(cells[1].style.textAlign).toBe("right");
  expect(cells[1].querySelector("strong")?.textContent).toBe("2");
  expect(screen.getByText("After")).toBeTruthy();
});

test("code blocks show their language and a copy button; rules render", () => {
  const { container } = render(<Markdown text={"```ts\nconst x = 1;\n```\n\n---"} />);
  expect(screen.getByText("ts")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Copy" })).toBeTruthy();
  expect(container.querySelector("hr")).toBeTruthy();
});

test("chart blocks accept plain Chart.js JSON only; anything else stays code", () => {
  const ok = '{"type":"bar","data":{"labels":["a","b"],"datasets":[{"label":"n","data":[1,2]}]}}';
  expect(chartSpec(ok)?.type).toBe("bar");
  expect(chartSpec("{type: 'bar'}")).toBeNull();
  expect(chartSpec('{"type":"evil","data":{"datasets":[{"data":[1]}]}}')).toBeNull();
  expect(chartSpec('{"type":"line","data":{"datasets":[]}}')).toBeNull();
  expect(chartSpec(JSON.stringify({ type: "line", data: { datasets: [{ data: Array(5001).fill(1) }] } }))).toBeNull();
  render(<Markdown text={"```chart\nnot json\n```"} />);
  expect(screen.getByText("not json")).toBeTruthy();
});

test("text glued to a closing fence is kept after the code block", () => {
  render(<Markdown text={"```sql\nSELECT 1\n```Plan: index scan."} />);
  expect(screen.getByText("SELECT 1")).toBeTruthy();
  expect(screen.getByText("Plan: index scan.")).toBeTruthy();
});

test("chat files: images show inline and file names open a sandboxed preview", async () => {
  const asked: string[] = [];
  const resolve = (path: string) => { asked.push(path); return Promise.resolve(`orkivo-preview://localhost/t/${path}`); };
  render(
    <FilePreview.Provider value={resolve}>
      <Markdown text={"![Chart](/data/c1/preview.png)\n\nOpen `report.html` or `notes.txt`."} />
    </FilePreview.Provider>,
  );
  expect((await screen.findByRole("img", { name: "Chart" })).getAttribute("src")).toBe("orkivo-preview://localhost/t//data/c1/preview.png");
  expect(screen.getByText("notes.txt").tagName).toBe("CODE");
  fireEvent.click(screen.getByRole("button", { name: "report.html" }));
  const frame = await screen.findByTitle("Preview of report.html");
  expect(frame.getAttribute("sandbox")).toBe("allow-scripts");
  expect(asked).toEqual(["/data/c1/preview.png", "report.html"]);
});

test("without a chat folder, file names stay text", () => {
  render(<Markdown text={"See `report.html`"} />);
  expect(screen.getByText("report.html").tagName).toBe("CODE");
});

test("links and bare URLs open outside the app, without the sentence's punctuation", () => {
  render(<Markdown text={"See [docs](https://a.dev/x), **https://b.dev/y_z_1** (https://c.dev/p?q=1). https://d.dev/W_(x)! `https://e.dev`"} />);
  const links = screen.getAllByRole("link");
  expect(links.map((a) => a.getAttribute("href"))).toEqual(["https://a.dev/x", "https://b.dev/y_z_1", "https://c.dev/p?q=1", "https://d.dev/W_(x)"]);
  for (const a of links) expect(a).toHaveAttribute("target", "_blank");
});
