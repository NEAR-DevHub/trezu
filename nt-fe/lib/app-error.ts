import { isAxiosError } from "axios";
import { APP_CONTACT_US_URL } from "@/constants/config";
import { NEAR_NETWORK_ID } from "@/constants/network-ids";
import { getExplorerTxUrl } from "@/lib/blockchain-utils";
import { isUserRejection } from "@/lib/wallet-errors";

export const APP_ERROR_CODES = [
    "SERVICE_UNAVAILABLE",
    "SPONSORSHIP_NOT_AVAILABLE",
    "SPONSOR_DAILY_LIMIT",
    "NOT_AUTHORIZED",
    "REQUEST_REJECTED",
    "DELEGATE_EXPIRED",
    "RPC_UNAVAILABLE",
    "TX_STATUS_UNKNOWN",
    "TX_FAILED",
    "WALLET_REJECTED",
    "WALLET_FAILED",
    "UNEXPECTED",
] as const;
export type AppErrorCode = (typeof APP_ERROR_CODES)[number];

export const TX_FAILURE_REASONS = [
    "INSUFFICIENT_BALANCE",
    "INSUFFICIENT_STORAGE",
    "REQUEST_EXPIRED",
    "REQUEST_NOT_ACTIVE",
    "ALREADY_VOTED",
    "RECIPIENT_NOT_REGISTERED",
    "INSUFFICIENT_PERMISSIONS",
    "OUT_OF_GAS",
    "UNKNOWN",
] as const;
export type TxFailureReason = (typeof TX_FAILURE_REASONS)[number];

const FUNDS_STATES = ["none", "not_sent", "unknown", "failed_onchain"] as const;
export type FundsState = (typeof FUNDS_STATES)[number];

export interface AppError {
    code: AppErrorCode;
    fundsState: FundsState;
    retryable: boolean;
    requestId?: string;
    txHash?: string;
    reason?: TxFailureReason;
}

const REQUEST_ID_HEADER = "x-request-id";

/**
 * A relay the backend accepted (`202`) and later reported as failed, over
 * the SSE stream or the status endpoint. Carries the same error body an
 * HTTP failure would have.
 */
export class RelaySubmissionFailedError extends Error {
    constructor(
        public readonly envelope: object,
        public readonly submissionId: string,
    ) {
        super(`Relay submission ${submissionId} failed`);
        this.name = "RelaySubmissionFailedError";
    }
}

const SHOWN = Symbol.for("trezu.errorShownToUser");

/** Flag an error the user has already been told about, so callers further up
 * the stack that catch it again do not stack a second message on top. */
export function markShownToUser(error: unknown): void {
    if (typeof error === "object" && error !== null) {
        (error as Record<symbol, unknown>)[SHOWN] = true;
    }
}

export function wasShownToUser(error: unknown): boolean {
    return (
        typeof error === "object" &&
        error !== null &&
        (error as Record<symbol, unknown>)[SHOWN] === true
    );
}

function oneOf<T extends string>(
    values: readonly T[],
    value: unknown,
): T | undefined {
    return values.find((candidate) => candidate === value);
}

/**
 * Normalize anything thrown by a user action into the error the UI renders.
 * The backend says which error and what state the funds are in; an envelope
 * it did not send (network failure, legacy string body) is classified here.
 */
export function toAppError(error: unknown): AppError {
    if (isUserRejection(error)) {
        return {
            code: "WALLET_REJECTED",
            fundsState: "not_sent",
            retryable: true,
        };
    }
    if (error instanceof RelaySubmissionFailedError) {
        return fromEnvelope(
            error.envelope as Record<string, unknown>,
            undefined,
        );
    }
    if (!isAxiosError(error)) {
        return {
            code: "WALLET_FAILED",
            fundsState: "not_sent",
            retryable: true,
        };
    }

    const response = error.response;
    if (!response) {
        return {
            code: "SERVICE_UNAVAILABLE",
            fundsState: "none",
            retryable: true,
        };
    }

    const headerValue = response.headers?.[REQUEST_ID_HEADER];
    const requestId = typeof headerValue === "string" ? headerValue : undefined;
    const envelope = (response.data as { error?: unknown } | undefined)?.error;

    if (typeof envelope === "object" && envelope !== null) {
        return fromEnvelope(envelope as Record<string, unknown>, requestId);
    }

    // A body without the envelope proves nothing about a server-side failure,
    // so it is never reported as "not sent".
    const serverFailed = response.status >= 500;
    return {
        code: response.status === 503 ? "SERVICE_UNAVAILABLE" : "UNEXPECTED",
        fundsState: serverFailed ? "unknown" : "none",
        retryable: serverFailed,
        requestId,
    };
}

function fromEnvelope(
    body: Record<string, unknown>,
    requestId: string | undefined,
): AppError {
    const details = (body.details ?? {}) as Record<string, unknown>;
    const code = oneOf(APP_ERROR_CODES, body.code);
    return {
        code: code ?? "UNEXPECTED",
        fundsState: oneOf(FUNDS_STATES, body.funds_state) ?? "unknown",
        retryable: body.retryable === true,
        requestId,
        txHash:
            typeof details.tx_hash === "string" ? details.tx_hash : undefined,
        reason: oneOf(TX_FAILURE_REASONS, details.reason),
    };
}

export type AppErrorActionKind =
    | "viewRequests"
    | "viewOnExplorer"
    | "contactUs";

export interface AppErrorAction {
    kind: AppErrorActionKind;
    href: string;
}

/**
 * The one action worth offering for an error, if any: the requests list when
 * the outcome is unknown, the explorer when a landed transaction failed for a
 * reason we don't classify, and support when the plan's sponsorship ran out.
 */
export function appErrorAction(
    error: AppError,
    treasuryId: string,
): AppErrorAction | undefined {
    switch (error.code) {
        case "TX_STATUS_UNKNOWN":
            return {
                kind: "viewRequests",
                href: `/${treasuryId}/requests?tab=InProgress`,
            };
        case "TX_FAILED": {
            if ((error.reason ?? "UNKNOWN") !== "UNKNOWN" || !error.txHash) {
                return undefined;
            }
            const href = getExplorerTxUrl(NEAR_NETWORK_ID, error.txHash);
            return href ? { kind: "viewOnExplorer", href } : undefined;
        }
        case "SPONSORSHIP_NOT_AVAILABLE":
            return { kind: "contactUs", href: APP_CONTACT_US_URL };
        default:
            return undefined;
    }
}
