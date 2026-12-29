// Compiles the TypeScript and copies the two static files into dist/.
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, rmSync } from "node:fs";
import { createRequire } from "node:module";

rmSync("dist", { recursive: true, force: true });
mkdirSync("dist");
const tsc = createRequire(import.meta.url).resolve("typescript/bin/tsc");
execFileSync(process.execPath, [tsc, "-p", "ui/tsconfig.json"], { stdio: "inherit" });
for (const file of ["index.html", "styles.css"]) cpSync(`ui/${file}`, `dist/${file}`);
