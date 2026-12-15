// File-type icons from Material Icon Theme (MIT, github.com/material-extensions/vscode-material-icon-theme),
// the icons VS Code users know. Only the ones imported here are bundled.
import audio from "material-icon-theme/icons/audio.svg";
import c from "material-icon-theme/icons/c.svg";
import certificate from "material-icon-theme/icons/certificate.svg";
import changelog from "material-icon-theme/icons/changelog.svg";
import consoleIcon from "material-icon-theme/icons/console.svg";
import cpp from "material-icon-theme/icons/cpp.svg";
import csharp from "material-icon-theme/icons/csharp.svg";
import css from "material-icon-theme/icons/css.svg";
import database from "material-icon-theme/icons/database.svg";
import docker from "material-icon-theme/icons/docker.svg";
import documentIcon from "material-icon-theme/icons/document.svg";
import eslint from "material-icon-theme/icons/eslint.svg";
import file from "material-icon-theme/icons/file.svg";
import font from "material-icon-theme/icons/font.svg";
import git from "material-icon-theme/icons/git.svg";
import go from "material-icon-theme/icons/go.svg";
import html from "material-icon-theme/icons/html.svg";
import image from "material-icon-theme/icons/image.svg";
import java from "material-icon-theme/icons/java.svg";
import javascript from "material-icon-theme/icons/javascript.svg";
import json from "material-icon-theme/icons/json.svg";
import kotlin from "material-icon-theme/icons/kotlin.svg";
import lock from "material-icon-theme/icons/lock.svg";
import log from "material-icon-theme/icons/log.svg";
import makefile from "material-icon-theme/icons/makefile.svg";
import markdown from "material-icon-theme/icons/markdown.svg";
import nodejs from "material-icon-theme/icons/nodejs.svg";
import pdf from "material-icon-theme/icons/pdf.svg";
import php from "material-icon-theme/icons/php.svg";
import prettier from "material-icon-theme/icons/prettier.svg";
import python from "material-icon-theme/icons/python.svg";
import react from "material-icon-theme/icons/react.svg";
import reactTs from "material-icon-theme/icons/react_ts.svg";
import readme from "material-icon-theme/icons/readme.svg";
import ruby from "material-icon-theme/icons/ruby.svg";
import rust from "material-icon-theme/icons/rust.svg";
import sass from "material-icon-theme/icons/sass.svg";
import settings from "material-icon-theme/icons/settings.svg";
import svelte from "material-icon-theme/icons/svelte.svg";
import svg from "material-icon-theme/icons/svg.svg";
import swift from "material-icon-theme/icons/swift.svg";
import table from "material-icon-theme/icons/table.svg";
import tailwind from "material-icon-theme/icons/tailwindcss.svg";
import toml from "material-icon-theme/icons/toml.svg";
import tsconfig from "material-icon-theme/icons/tsconfig.svg";
import tune from "material-icon-theme/icons/tune.svg";
import typescript from "material-icon-theme/icons/typescript.svg";
import video from "material-icon-theme/icons/video.svg";
import vite from "material-icon-theme/icons/vite.svg";
import vue from "material-icon-theme/icons/vue.svg";
import xml from "material-icon-theme/icons/xml.svg";
import yaml from "material-icon-theme/icons/yaml.svg";
import zip from "material-icon-theme/icons/zip.svg";

const BY_EXTENSION: [string, string[]][] = [
  [typescript, ["ts", "mts", "cts"]],
  [reactTs, ["tsx"]],
  [javascript, ["js", "mjs", "cjs"]],
  [react, ["jsx"]],
  [json, ["json", "jsonc", "json5"]],
  [markdown, ["md", "mdx"]],
  [rust, ["rs"]],
  [python, ["py", "pyi"]],
  [go, ["go"]],
  [css, ["css"]],
  [sass, ["scss", "sass"]],
  [html, ["html", "htm"]],
  [vue, ["vue"]],
  [svelte, ["svelte"]],
  [php, ["php"]],
  [ruby, ["rb"]],
  [swift, ["swift"]],
  [kotlin, ["kt", "kts"]],
  [java, ["java"]],
  [c, ["c", "h"]],
  [cpp, ["cpp", "cc", "cxx", "hpp"]],
  [csharp, ["cs"]],
  [yaml, ["yml", "yaml"]],
  [toml, ["toml"]],
  [xml, ["xml", "plist"]],
  [svg, ["svg"]],
  [image, ["png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "avif"]],
  [pdf, ["pdf"]],
  [zip, ["zip", "tar", "gz", "tgz", "7z", "rar", "xz"]],
  [consoleIcon, ["sh", "bash", "zsh", "fish", "ps1", "bat", "cmd"]],
  [database, ["sql", "db", "sqlite"]],
  [table, ["csv", "tsv", "xls", "xlsx", "ods"]],
  [font, ["ttf", "otf", "woff", "woff2"]],
  [video, ["mp4", "mov", "webm", "mkv", "avi"]],
  [audio, ["mp3", "wav", "ogg", "flac", "m4a"]],
  [settings, ["ini", "conf", "cfg"]],
  [tune, ["env"]],
  [lock, ["lock"]],
  [log, ["log"]],
  [documentIcon, ["txt", "rst", "doc", "docx", "rtf"]],
];
const EXTENSIONS = new Map(BY_EXTENSION.flatMap(([icon, exts]) => exts.map((e) => [e, icon] as const)));

/** Whole file names that have their own icon, matched before the extension (any case). */
const NAMES = new Map<string, string>([
  ["package.json", nodejs], ["package-lock.json", nodejs], ["makefile", makefile],
  [".gitignore", git], [".gitattributes", git], [".gitmodules", git], ["readme.md", readme], ["changelog.md", changelog],
  ["license", certificate], ["license.md", certificate], ["license.txt", certificate], [".prettierrc", prettier],
]);

/** Families of names (`.env.local`, `tsconfig.app.json`, `vite.config.mts`), after the whole names. */
const SCRIPT = String.raw`\.[cm]?[jt]s`;
const FAMILIES: [RegExp, string][] = [
  [/^\.env(\..+)?$/, tune],
  [/^tsconfig(\..+)?\.json$/, tsconfig],
  [/^(dockerfile(\..+)?|.+\.dockerfile)$/, docker],
  [new RegExp(`^vite\\.config${SCRIPT}$`), vite],
  [new RegExp(`^eslint\\.config${SCRIPT}$`), eslint],
  [new RegExp(`^tailwind\\.config${SCRIPT}$`), tailwind],
];

/** The icon (an image URL) for a file path, by its name, then its extension; a plain file otherwise. */
export function fileIcon(path: string): string {
  const name = (path.split(/[\\/]/).at(-1) ?? path).toLowerCase();
  const dot = name.lastIndexOf(".");
  return NAMES.get(name) ?? FAMILIES.find(([pattern]) => pattern.test(name))?.[1]
    ?? (dot >= 0 ? EXTENSIONS.get(name.slice(dot + 1)) : undefined) ?? file;
}
