import file from "material-icon-theme/icons/file.svg";
import json from "material-icon-theme/icons/json.svg";
import makefile from "material-icon-theme/icons/makefile.svg";
import markdown from "material-icon-theme/icons/markdown.svg";
import nodejs from "material-icon-theme/icons/nodejs.svg";
import reactTs from "material-icon-theme/icons/react_ts.svg";
import readme from "material-icon-theme/icons/readme.svg";
import tune from "material-icon-theme/icons/tune.svg";
import typescript from "material-icon-theme/icons/typescript.svg";
import { expect, test } from "vitest";
import { fileIcon } from "@/fileIcons";

test("file icons follow the file name, then the extension", () => {
  expect(fileIcon("src/App.tsx")).toBe(reactTs);
  expect(fileIcon("src/ipc.ts")).toBe(typescript);
  expect(fileIcon("docs/notes.MD")).toBe(markdown);
  expect(fileIcon("README.md")).toBe(readme);
  expect(fileIcon("apps/desktop/package.json")).toBe(nodejs);
  expect(fileIcon("data.json")).toBe(json);
  expect(fileIcon(".env")).toBe(tune);
  expect(fileIcon("a.b\\Makefile")).toBe(makefile);
  expect(fileIcon("NOTICE")).toBe(file);
  expect(new Set([reactTs, typescript, markdown, file]).size).toBe(4);
});
