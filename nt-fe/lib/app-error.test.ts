import { describe, expect, test } from "bun:test";
import { AxiosError, type AxiosResponse } from "axios";
import {
    type AppError,
    type AppErrorAction,
    appErrorAction,
    RelaySubmissionFailedError,
    toAppError,
} from "./app-error";

function axiosError(
    status: number,
    data: unknown,
    headers: Record<string, string> = {},
): AxiosError {
    const response = { status, data, headers } as unknown as AxiosResponse;
    return new AxiosError("Request failed", "ERR", undefined, null, response);
}

describe("toAppError", () => {
    test("reads the envelope of a relay that failed after being accepted", () => {
        const error = toAppError(
            new RelaySubmissionFailedError(
                {
                    code: "TX_FAILED",
                    funds_state: "failed_onchain",
                    retryable: false,
                    details: { tx_hash: "8xQk", reason: "REQUEST_EXPIRED" },
                },
                "0190",
            ),
        );
        expect(error).toEqual({
            code: "TX_FAILED",
            fundsState: "failed_onchain",
            retryable: false,
            requestId: undefined,
            txHash: "8xQk",
            reason: "REQUEST_EXPIRED",
        });
    });

    test("keeps an expired signature distinct from a generic rejection", () => {
        const error = toAppError(
            axiosError(400, {
                error: {
                    code: "DELEGATE_EXPIRED",
                    funds_state: "not_sent",
                    retryable: true,
                    details: {},
                },
            }),
        );
        expect(error.code).toBe("DELEGATE_EXPIRED");
        expect(error.fundsState).toBe("not_sent");
        expect(error.retryable).toBe(true);
    });

    test("reads the backend envelope and the request id header", () => {
        const error = toAppError(
            axiosError(
                422,
                {
                    error: {
                        code: "TX_FAILED",
                        funds_state: "failed_onchain",
                        retryable: false,
                        details: { tx_hash: "8xQk", reason: "ALREADY_VOTED" },
                    },
                },
                { "x-request-id": "a1b2c3d4e5f6" },
            ),
        );
        expect(error).toEqual({
            code: "TX_FAILED",
            fundsState: "failed_onchain",
            retryable: false,
            requestId: "a1b2c3d4e5f6",
            txHash: "8xQk",
            reason: "ALREADY_VOTED",
        });
    });

    test("reads a low-balance treasury's daily sponsorship limit", () => {
        const error = toAppError(
            axiosError(429, {
                error: {
                    code: "SPONSOR_DAILY_LIMIT",
                    funds_state: "not_sent",
                    retryable: false,
                    details: {},
                },
            }),
        );
        expect(error.code).toBe("SPONSOR_DAILY_LIMIT");
        expect(error.fundsState).toBe("not_sent");
    });

    test("keeps an unknown outcome as unknown", () => {
        const error = toAppError(
            axiosError(504, {
                error: {
                    code: "TX_STATUS_UNKNOWN",
                    funds_state: "unknown",
                    retryable: true,
                    details: {},
                },
            }),
        );
        expect(error.code).toBe("TX_STATUS_UNKNOWN");
        expect(error.fundsState).toBe("unknown");
    });

    test("falls back to UNEXPECTED for a code it does not know", () => {
        const error = toAppError(
            axiosError(500, {
                error: {
                    code: "BRAND_NEW",
                    funds_state: "none",
                    retryable: true,
                },
            }),
        );
        expect(error.code).toBe("UNEXPECTED");
        expect(error.fundsState).toBe("none");
    });

    test("does not claim funds are untouched for a legacy 5xx body", () => {
        const error = toAppError(
            axiosError(500, { success: false, error: "Failed to relay" }),
        );
        expect(error.code).toBe("UNEXPECTED");
        expect(error.fundsState).toBe("unknown");
    });

    test("maps a request with no response to SERVICE_UNAVAILABLE", () => {
        const error = toAppError(
            new AxiosError("Network Error", "ERR_NETWORK"),
        );
        expect(error.code).toBe("SERVICE_UNAVAILABLE");
        expect(error.retryable).toBe(true);
    });

    test("separates a wallet cancel from a wallet failure", () => {
        expect(toAppError(new Error("User rejected the request")).code).toBe(
            "WALLET_REJECTED",
        );
        expect(toAppError(new Error("couldnt_parse_arg_tx")).code).toBe(
            "WALLET_FAILED",
        );
    });
});

describe("appErrorAction", () => {
    const base: AppError = {
        code: "UNEXPECTED",
        fundsState: "none",
        retryable: true,
    };

    test("unknown outcome links to the in-progress requests", () => {
        expect(
            appErrorAction({ ...base, code: "TX_STATUS_UNKNOWN" }, "dao.near"),
        ).toEqual({
            kind: "viewRequests",
            href: "/dao.near/requests?tab=InProgress",
        });
    });

    test("unclassified on-chain failure links to the explorer", () => {
        const failed: AppError = {
            ...base,
            code: "TX_FAILED",
            fundsState: "failed_onchain",
            txHash: "8xQk",
        };
        const explorer: AppErrorAction = {
            kind: "viewOnExplorer",
            href: "https://nearblocks.io/txns/8xQk",
        };
        expect(appErrorAction({ ...failed, reason: "UNKNOWN" }, "d")).toEqual(
            explorer,
        );
        expect(appErrorAction(failed, "d")).toEqual(explorer);
        expect(
            appErrorAction({ ...failed, reason: "ALREADY_VOTED" }, "d"),
        ).toBeUndefined();
        expect(
            appErrorAction({ ...failed, txHash: undefined }, "d"),
        ).toBeUndefined();
    });

    test("exhausted sponsorship links to contact us", () => {
        expect(
            appErrorAction({ ...base, code: "SPONSORSHIP_NOT_AVAILABLE" }, "d"),
        ).toEqual({ kind: "contactUs", href: "https://trezu.org/contact-us" });
    });

    test("other codes offer nothing", () => {
        expect(appErrorAction(base, "d")).toBeUndefined();
        expect(
            appErrorAction({ ...base, code: "RPC_UNAVAILABLE" }, "d"),
        ).toBeUndefined();
    });
});
