import type { FunctionCallAction } from "@/lib/proposals-api";
import { decodeArgs } from "@/lib/utils";

/** A bulk-payment list id: the hex SHA-256 of the list, as the contract requires. */
const LIST_ID_RE = /^[0-9a-fA-F]{64}$/;

export function isBulkListId(value: unknown): value is string {
    return typeof value === "string" && LIST_ID_RE.test(value);
}

export interface BulkPaymentTarget {
    /** The bulk-payment contract the proposal called; its list lives there. */
    contractId: string;
    listId: string;
}

/**
 * Recognize a bulk-payment proposal by call shape and return the contract it
 * targets (mirrors `BulkPayment::from_function_call` in nt-be):
 * - `approve_list { list_id }` (NEAR lists): the FunctionCall receiver;
 * - `ft_transfer_call` / `mt_transfer_call { receiver_id, msg: list_id }`
 *   (token lists): the transfer's `receiver_id`.
 *
 * The contract comes from the proposal, not from configuration, so proposals
 * made against a previous bulk-payment contract keep reading from it.
 */
export function getBulkPaymentTarget(functionCall: {
    receiver_id: string;
    actions: FunctionCallAction[];
}): BulkPaymentTarget | null {
    const action = functionCall.actions.find(
        (a) =>
            a.method_name === "approve_list" ||
            a.method_name === "ft_transfer_call" ||
            a.method_name === "mt_transfer_call",
    );
    if (!action) return null;
    const args = decodeArgs(action.args);
    if (!args) return null;

    if (action.method_name === "approve_list") {
        return isBulkListId(args.list_id)
            ? { contractId: functionCall.receiver_id, listId: args.list_id }
            : null;
    }
    if (isBulkListId(args.msg) && typeof args.receiver_id === "string") {
        return { contractId: args.receiver_id, listId: args.msg };
    }
    return null;
}
