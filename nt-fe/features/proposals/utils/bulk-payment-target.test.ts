import { describe, expect, it } from "bun:test";
import type { Proposal } from "@/lib/proposals-api";
import { jsonToBase64 } from "@/lib/utils";
import { getBulkPaymentTarget } from "./bulk-payment-target";
import { extractBatchPaymentRequestData } from "./proposal-extractors";
import { getProposalUIKind } from "./proposal-utils";

const LIST_ID =
    "41a7f386b9590fc65a483e7789c9b59446356dc569426b423d96bb9f8a648693";

function fcProposal(
    receiverId: string,
    methodName: string,
    args: Record<string, unknown>,
    deposit = "1",
): Proposal {
    return {
        id: 1,
        proposer: "alice.near",
        description: "",
        kind: {
            FunctionCall: {
                receiver_id: receiverId,
                actions: [
                    {
                        method_name: methodName,
                        args: jsonToBase64(args),
                        deposit,
                        gas: "150000000000000",
                    },
                ],
            },
        },
        status: "Approved",
        submission_time: "0",
        vote_counts: {},
        votes: {},
        last_actions_log: null,
    } as Proposal;
}

function functionCall(p: Proposal) {
    if (!("FunctionCall" in p.kind)) throw new Error("not a FunctionCall");
    return p.kind.FunctionCall;
}

// Old proposals called the deprecated bulkpayment.near factory; new ones
// bulk-helper.near. Both
// must resolve to the contract the proposal called, whatever is configured.
describe.each(["bulkpayment.near", "bulk-helper.near"])(
    "bulk payment on %s",
    (contract) => {
        it("approve_list: contract is the call receiver", () => {
            const p = fcProposal(
                contract,
                "approve_list",
                { list_id: LIST_ID },
                "5000",
            );
            expect(getBulkPaymentTarget(functionCall(p))).toEqual({
                contractId: contract,
                listId: LIST_ID,
            });
            expect(getProposalUIKind(p)).toBe("Batch Payment Request");
            const data = extractBatchPaymentRequestData(p);
            expect(data.contractId).toBe(contract);
            expect(data.batchId).toBe(LIST_ID);
        });

        it("ft_transfer_call: contract is the transfer receiver", () => {
            const p = fcProposal("usdc.near", "ft_transfer_call", {
                receiver_id: contract,
                amount: "7",
                msg: LIST_ID,
            });
            expect(getBulkPaymentTarget(functionCall(p))?.contractId).toBe(
                contract,
            );
            expect(getProposalUIKind(p)).toBe("Batch Payment Request");
            expect(extractBatchPaymentRequestData(p).contractId).toBe(contract);
        });

        it("mt_transfer_call: contract is the transfer receiver", () => {
            const p = fcProposal("intents.near", "mt_transfer_call", {
                receiver_id: contract,
                token_id: "nep141:usdc.near",
                amount: "9",
                msg: LIST_ID,
            });
            expect(getProposalUIKind(p)).toBe("Batch Payment Request");
            expect(extractBatchPaymentRequestData(p).contractId).toBe(contract);
        });
    },
);

describe("not a bulk payment", () => {
    it("ft_transfer_call whose msg is not a list id", () => {
        const p = fcProposal("usdc.near", "ft_transfer_call", {
            receiver_id: "v2.ref-finance.near",
            amount: "7",
            msg: '{"actions":[]}',
        });
        expect(getBulkPaymentTarget(functionCall(p))).toBeNull();
        expect(getProposalUIKind(p)).not.toBe("Batch Payment Request");
    });

    it("approve_list with a malformed list id", () => {
        const p = fcProposal("bulk-helper.near", "approve_list", {
            list_id: "not-a-list",
        });
        expect(getBulkPaymentTarget(functionCall(p))).toBeNull();
    });

    it("bulk shape on an unknown contract is a plain payment", () => {
        const ft = fcProposal("usdc.near", "ft_transfer_call", {
            receiver_id: "evil.near",
            amount: "7",
            msg: LIST_ID,
        });
        expect(getBulkPaymentTarget(functionCall(ft))).toBeNull();
        expect(getProposalUIKind(ft)).toBe("Payment Request");

        const near = fcProposal("evil.near", "approve_list", {
            list_id: LIST_ID,
        });
        expect(getBulkPaymentTarget(functionCall(near))).toBeNull();
        expect(getProposalUIKind(near)).not.toBe("Batch Payment Request");
    });
});
