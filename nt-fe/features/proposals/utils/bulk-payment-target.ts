import { BULK_PAYMENT_CONTRACT_ID } from "@/lib/bulk-payment-api";
import type { FunctionCallAction } from "@/lib/proposals-api";
import { decodeArgs } from "@/lib/utils";

/** The deprecated bulk-payment factory; older proposals funded lists on it. */
const DEPRECATED_BULK_PAYMENT_CONTRACT_ID = "bulkpayment.near";

/**
 * Bulk-payment contracts we trust (mirrors `is_known_bulk_contract` in
 * nt-be). Any other contract could serve a made-up list while keeping the
 * funds, so a call to it is shown as a plain payment to that contract.
 */
function isKnownBulkContract(contractId: string): boolean {
    return (
        contractId === BULK_PAYMENT_CONTRACT_ID ||
        contractId === DEPRECATED_BULK_PAYMENT_CONTRACT_ID
    );
}

/** A bulk-payment list id: the hex SHA-256 of the list, as the contract requires. */
const LIST_ID_RE = /^[0-9a-fA-F]{64}$/;

function isBulkListId(value: unknown): value is string {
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
 * The contract comes from the proposal, so proposals made against the
 * deprecated factory keep reading from it; it must be a known contract.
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

    const target =
        action.method_name === "approve_list"
            ? { contractId: functionCall.receiver_id, listId: args.list_id }
            : { contractId: args.receiver_id, listId: args.msg };
    return typeof target.contractId === "string" &&
        isKnownBulkContract(target.contractId) &&
        isBulkListId(target.listId)
        ? target
        : null;
}
