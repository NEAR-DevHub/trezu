import { describe, expect, test } from "bun:test";
import { pruneUnselectable } from "./selection-utils";

const items = [{ id: 164 }, { id: 165 }, { id: 166 }];

describe("pruneUnselectable", () => {
    test("drops a ticked row that was voted on elsewhere and keeps the rest", () => {
        const selection = { "164": true, "165": true, "166": true };
        const next = pruneUnselectable(selection, items, (p) => p.id !== 166);
        expect(next).toEqual({ "164": true, "165": true });
    });

    test("returns the same object when every ticked row is still votable", () => {
        const selection = { "164": true };
        expect(pruneUnselectable(selection, items, () => true)).toBe(selection);
    });

    test("ignores unvotable rows that were never ticked", () => {
        const selection = { "164": true };
        expect(pruneUnselectable(selection, items, (p) => p.id === 164)).toBe(
            selection,
        );
    });

    test("leaves ids that are not in the current data alone", () => {
        const selection = { "999": true };
        expect(pruneUnselectable(selection, items, () => false)).toBe(
            selection,
        );
    });
});
