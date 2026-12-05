import { useQuery } from "@tanstack/react-query";
import {
    getBulkPaymentListStatus,
    getBulkPaymentTransactions,
    getBulkPaymentTransactionHash,
} from "@/lib/api";

/**
 * Query hook to get bulk payment list status
 * Returns status including counts of processed/pending payments
 */
export function useBulkPaymentListStatus(
    listId: string | null | undefined,
    contractId?: string,
) {
    return useQuery({
        queryKey: ["bulkPaymentListStatus", contractId ?? null, listId],
        queryFn: () => getBulkPaymentListStatus(listId!, contractId),
        enabled: !!listId,
        staleTime: 1000 * 30, // 30 seconds (status can change as payments process)
    });
}

/**
 * Query hook to get all payment transactions for a bulk payment list
 * Returns the list of completed payment transactions with block heights
 */
export function useBulkPaymentTransactions(
    listId: string | null | undefined,
    contractId?: string,
) {
    return useQuery({
        queryKey: ["bulkPaymentTransactions", contractId ?? null, listId],
        queryFn: () => getBulkPaymentTransactions(listId!, contractId),
        enabled: !!listId,
        staleTime: 1000 * 60, // 1 minute (transaction data doesn't change once complete)
    });
}

/**
 * Query hook to get the transaction hash for a specific payment recipient
 * Returns the blockchain transaction hash for a completed payment
 */
export function useBulkPaymentTransactionHash(
    listId: string | null | undefined,
    recipient: string | null | undefined,
    contractId?: string,
) {
    return useQuery({
        queryKey: [
            "bulkPaymentTransactionHash",
            contractId ?? null,
            listId,
            recipient,
        ],
        queryFn: () =>
            getBulkPaymentTransactionHash(listId!, recipient!, contractId),
        enabled: !!listId && !!recipient,
        staleTime: 1000 * 60 * 60, // 1 hour (transaction hashes are immutable)
    });
}
