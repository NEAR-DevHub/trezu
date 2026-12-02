/**
 * Drops ticked rows that can no longer take the user's vote. Returns the same
 * object when nothing changed so React can skip a re-render.
 */
export function pruneUnselectable<T extends { id: number }>(
    selection: Record<string, boolean>,
    items: T[],
    canSelect: (item: T) => boolean,
): Record<string, boolean> {
    const staleIds = items
        .filter((item) => selection[item.id.toString()] && !canSelect(item))
        .map((item) => item.id.toString());
    if (staleIds.length === 0) return selection;
    const next = { ...selection };
    for (const id of staleIds) delete next[id];
    return next;
}
