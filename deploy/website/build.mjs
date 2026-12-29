// Preserve the legacy command for existing deployment jobs.
import { spawnSync } from "node:child_process";
const result = spawnSync("cargo", ["run", "--locked", "-p", "xtask", "--", "website"], {
  cwd: new URL("../../", import.meta.url),
  stdio: "inherit",
});
if (result.error) throw result.error;
process.exitCode = result.status ?? 1;
