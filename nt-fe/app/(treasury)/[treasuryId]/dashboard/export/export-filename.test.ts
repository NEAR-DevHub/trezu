import { describe, expect, it } from "bun:test";
import { spawnSync } from "node:child_process";
import { buildExportFilename } from "./export-filename";

// The bug only shows outside UTC, and the process time zone is fixed at
// startup, so each zone runs in its own child process.
const SCRIPT = `
import { endOfDay, startOfDay } from "date-fns";
import { buildExportFilename } from "./export-filename";
const from = startOfDay(new Date(2026, 9, 16, 12));
const to = endOfDay(new Date(2026, 9, 23, 12));
console.log(buildExportFilename("dao.near", from, to, "csv"));
`;

function filenameIn(timeZone: string): string {
    const result = spawnSync(process.execPath, ["-e", SCRIPT], {
        cwd: import.meta.dir,
        env: { ...process.env, TZ: timeZone },
        encoding: "utf8",
    });
    if (result.status !== 0) {
        throw new Error(result.stderr);
    }
    return result.stdout.trim();
}

describe("buildExportFilename", () => {
    const expected = "balance_changes_dao.near_2026-10-16_to_2026-10-23.csv";

    it("uses the picked dates ahead of UTC", () => {
        expect(filenameIn("Europe/Kiev")).toBe(expected);
        expect(filenameIn("Asia/Tokyo")).toBe(expected);
    });

    it("uses the picked dates behind UTC", () => {
        expect(filenameIn("America/New_York")).toBe(expected);
    });

    it("uses the picked dates in UTC", () => {
        expect(filenameIn("UTC")).toBe(expected);
    });

    it("keeps the document type", () => {
        expect(
            buildExportFilename(
                "dao.near",
                new Date(2026, 0, 1),
                new Date(2026, 0, 31),
                "xlsx",
            ),
        ).toBe("balance_changes_dao.near_2026-01-01_to_2026-01-31.xlsx");
    });
});
