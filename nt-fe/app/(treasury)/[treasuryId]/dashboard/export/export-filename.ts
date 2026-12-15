import { format } from "date-fns";

/**
 * Name of the downloaded export file. The dates are the ones the user picked
 * in the calendar, formatted in local time: converting the local start and
 * end of day to UTC first would shift them by a day outside UTC.
 */
export function buildExportFilename(
    treasuryId: string,
    from: Date,
    to: Date,
    documentType: string,
): string {
    return `balance_changes_${treasuryId}_${format(from, "yyyy-MM-dd")}_to_${format(to, "yyyy-MM-dd")}.${documentType}`;
}
