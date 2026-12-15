import file from "material-icon-theme/icons/file.svg";
import json from "material-icon-theme/icons/json.svg";
import makefile from "material-icon-theme/icons/makefile.svg";
import markdown from "material-icon-theme/icons/markdown.svg";
import nodejs from "material-icon-theme/icons/nodejs.svg";
import reactTs from "material-icon-theme/icons/react_ts.svg";
import readme from "material-icon-theme/icons/readme.svg";
import tune from "material-icon-theme/icons/tune.svg";
import docker from "material-icon-theme/icons/docker.svg";
import tsconfig from "material-icon-theme/icons/tsconfig.svg";
import vite from "material-icon-theme/icons/vite.svg";
import eslint from "material-icon-theme/icons/eslint.svg";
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
  // Families of names, whatever follows.
  expect(fileIcon(".env.local")).toBe(tune);
  expect(fileIcon("tsconfig.node.json")).toBe(tsconfig);
  expect(fileIcon("Dockerfile.dev")).toBe(docker);
  expect(fileIcon("api.dockerfile")).toBe(docker);
  expect(fileIcon("vite.config.mts")).toBe(vite);
  expect(fileIcon("eslint.config.mjs")).toBe(eslint);
  expect(fileIcon("environment.ts")).toBe(typescript);
  expect(new Set([reactTs, typescript, markdown, file]).size).toBe(4);
});
