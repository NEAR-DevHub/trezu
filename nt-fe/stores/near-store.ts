"use client";

import {
    type ConnectorAction,
    NearConnector,
    type SignedMessage,
} from "@hot-labs/near-connect";
import type { SignDelegateActionsParams } from "@hot-labs/near-connect/build/types";
import { useQueryClient } from "@tanstack/react-query";
import SignClient from "@walletconnect/sign-client";
import posthog from "posthog-js";
import { toast } from "sonner";
import { create } from "zustand";
import { APP_WALLET_SETUP_URL } from "@/constants/config";
import { markPaymentPending } from "@/features/onboarding/payment-pending";
import { getAppErrorCopy, getNearStoreMessages } from "@/i18n/store-messages";
import { trackEvent } from "@/lib/analytics";
import {
    markDaoDirty,
    type RelayDelegateActionResponse,
    type RelaySubmissionStatus,
    refreshProposal,
    relayDelegateAction,
} from "@/lib/api";
import {
    appErrorAction,
    markShownToUser,
    RelaySubmissionFailedError,
    toAppError,
} from "@/lib/app-error";
import {
    type AuthUserInfo,
    acceptTerms as apiAcceptTerms,
    authLogin,
    authLogout,
    getAuthChallenge,
    getAuthMe,
} from "@/lib/auth-api";
import Big from "@/lib/big";
import {
    getKindFromProposal,
    type ProposalPermissionKind,
} from "@/lib/config-utils";
import { ensurePasskeyWallet } from "@/lib/passkey-wallet";
import {
    getLastProposalId,
    getProposal,
    type Proposal,
    type Vote as ProposalVote,
} from "@/lib/proposals-api";
import { awaitRelaySubmission } from "@/lib/relay-submissions";
import { reportError } from "@/lib/report-error";
import { clearSessionQueries } from "@/lib/session-query-cleanup";
import {
    estimateProposalStorage,
    estimateVoteStorage,
} from "@/lib/sputnik-storage";
import { cn } from "@/lib/utils";
import { isUserRejection } from "@/lib/wallet-errors";
import {
    DIRECT_TRIGGER_WALLET_IDS,
    isDirectTriggerWallet,
    SELECTED_WALLET_STORAGE_KEY,
    TARGET_WALLET_STORAGE_KEY,
    WALLET_IDS,
} from "@/lib/wallets";

/**
 * Ensures sandboxed iframes get bluetooth permission for Ledger Nano X BLE.
 * @hot-labs/near-connect doesn't yet include bluetooth in iframe allow attributes,
 * so we patch it via MutationObserver when iframes are added to the DOM.
 */
function ensureBluetoothIframePermission() {
    if (typeof document === "undefined") return;
    const observer = new MutationObserver((mutations) => {
        for (const mutation of mutations) {
            for (const node of mutation.addedNodes) {
                if (
                    node instanceof HTMLIFrameElement &&
                    node.getAttribute("sandbox")?.includes("allow-scripts")
                ) {
                    const allow = node.getAttribute("allow") || "";
                    if (!allow.includes("bluetooth")) {
                        node.setAttribute(
                            "allow",
                            allow + (allow ? " " : "") + "bluetooth *;",
                        );
                    }
                }
            }
        }
    });
    observer.observe(document.body, { childList: true, subtree: true });
}

// Fallbacks if WASM estimator fails to load
const FALLBACK_PROPOSAL_STORAGE_BYTES = Big(500);
const FALLBACK_VOTE_STORAGE_BYTES = Big(100);

// Gas budgeting for `act_proposal` (gas units; 1 TGas = 1e12).
const ONE_TGAS = Big("1000000000000");
// 25 TGas for running `act_proposal` itself plus its callback, on top of the
// inner call gas it forwards.
const ACT_PROPOSAL_OVERHEAD_GAS = ONE_TGAS.mul(25);
// Hard per-transaction prepaid-gas budget (mainnet `max_total_prepaid_gas`).
const TX_GAS_BUDGET = ONE_TGAS.mul(1000);
// Non-FunctionCall votes (transfers, governance) are lightweight and don't
// forward gas anywhere, so cap each at 100 TGas rather than handing them a
// large share of the transaction budget.
const NON_FUNCTION_CALL_VOTE_GAS = ONE_TGAS.mul(100);
// Floor for a non-FunctionCall vote when the batch is already over budget, so
// the action still carries valid (non-zero) gas even if the tx is rejected.
const MIN_VOTE_GAS = ONE_TGAS.mul(10);

/**
 * Required prepaid gas for an `act_proposal` on a FunctionCall proposal, in gas
 * units: the sum of the proposal's inner action gas plus
 * {@link ACT_PROPOSAL_OVERHEAD_GAS}. `act_proposal` forwards each inner action's
 * own gas to its cross-contract call, reserving it from its own remaining
 * budget, so it must itself be prepaid with at least that much or it fails
 * on-chain with "Exceeded the prepaid gas". Returns null for non-FunctionCall
 * proposals (transfers, governance), which are lightweight.
 */
function functionCallProposalGas(proposalKind: unknown): Big | null {
    if (
        !proposalKind ||
        typeof proposalKind !== "object" ||
        !("FunctionCall" in proposalKind)
    ) {
        return null;
    }
    const functionCall = (
        proposalKind as { FunctionCall?: { actions?: Array<{ gas?: string }> } }
    ).FunctionCall;
    const actions = functionCall?.actions ?? [];
    const innerGas = actions.reduce(
        (sum, action) => sum.add(Big(action?.gas ?? "0")),
        Big(0),
    );
    const required = innerGas.add(ACT_PROPOSAL_OVERHEAD_GAS);
    // A single action can never carry more than the whole-transaction budget.
    return required.gt(TX_GAS_BUDGET) ? TX_GAS_BUDGET : required;
}

/**
 * Distribute the {@link TX_GAS_BUDGET} across a batch of `act_proposal` votes.
 *
 * FunctionCall proposals are accounted first — each gets exactly what its inner
 * calls need (see {@link functionCallProposalGas}). Each remaining vote gets an
 * even share of what's left of the budget, capped at
 * {@link NON_FUNCTION_CALL_VOTE_GAS} and floored at {@link MIN_VOTE_GAS}. The gas
 * per vote is returned in the same order as `proposalKinds`.
 */
function distributeVoteGas(proposalKinds: unknown[]): string[] {
    const requiredGas = proposalKinds.map(functionCallProposalGas);
    const usedByFunctionCalls = requiredGas
        .filter((gas): gas is Big => gas !== null)
        .reduce((sum, gas) => sum.add(gas), Big(0));
    const remainingCount = requiredGas.filter((gas) => gas === null).length;
    const remainingBudget = TX_GAS_BUDGET.sub(usedByFunctionCalls);
    let perRemaining = MIN_VOTE_GAS;
    if (remainingCount > 0) {
        // Round down so rounding never pushes the batch over the budget.
        const evenShare = remainingBudget.div(remainingCount).round(0, 0);
        if (evenShare.gt(NON_FUNCTION_CALL_VOTE_GAS)) {
            perRemaining = NON_FUNCTION_CALL_VOTE_GAS;
        } else if (evenShare.gt(MIN_VOTE_GAS)) {
            perRemaining = evenShare;
        }
    }
    return requiredGas.map((gas) => (gas ?? perRemaining).toFixed(0));
}

export interface CreateProposalParams {
    treasuryId: string;
    proposal: {
        description: string;
        kind: any;
    };
    proposalBond: string;
    additionalTransactions?: Array<{
        receiverId: string;
        actions: ConnectorAction[];
    }>;
    /** Metric hint for the backend. "swap" | "payment" | "vote" | "other". Omit for non-tracked proposals. */
    proposalType?: string;
    /** True when payment recipient was selected from address book. */
    addressBookPayment?: boolean;
}

interface Vote {
    proposalId: number;
    vote: ProposalVote;
    proposal: Proposal;
}

// NEP-641 authorization purpose + bare recipient. Must match the backend's
// AUTH_PURPOSE / AUTH_RECIPIENT (nt-be/src/auth/handlers.rs).
const LOGIN_PURPOSE = "PROVE_OWNERSHIP" as const;
const LOGIN_RECIPIENT = "Trezu App";
// localStorage key @hot-labs/near-connect uses to remember the chosen wallet
// (so `connector.wallet()` resolves it on later calls and after reload).
// Our own copy of the forced direct-trigger wallet id (Ledger / EIP-712).
// SELECTED_WALLET_STORAGE_KEY alone isn't enough: on reload the connector must
// be rebuilt INCLUDING that wallet (not excluded), otherwise `connector.wallet()`
// can't resolve it and the user is signed out. We persist the forced target
// here and restore it on bare init().

// WalletConnect Core must be initialized exactly once per page. The connector
// is rebuilt whenever the excluded-wallet set changes (e.g. switching to the
// EIP-712 walletcontract button), so we memoize a single SignClient and reuse
// it across rebuilds. Re-initializing would trigger "WalletConnect Core is
// already initialized" and strand the in-flight session, dropping the
// signMessage result before it reaches the eip712 executor.
let walletConnectClient: ReturnType<typeof SignClient.init> | null = null;
function getWalletConnectClient(): ReturnType<typeof SignClient.init> {
    if (!walletConnectClient) {
        walletConnectClient = SignClient.init({
            projectId: "127abc3c78912e30217f188a8c6f22c0",
            metadata: {
                name: "Trezu App",
                description: "Confidential Multisig",
                url: location.origin,
                icons: ["/favicon_light.svg", "/favicon_dark.svg"],
            },
        });
    }
    return walletConnectClient;
}

interface NearStore {
    // Wallet state
    connector: NearConnector | null;
    // Comma-joined list of excluded wallet ids the current connector was built
    // with; used to decide whether it can be reused or must be rebuilt.
    connectorExcludeKey: string | null;
    walletAccountId: string | null; // Raw wallet account ID
    isInitializing: boolean;

    // Auth state
    isAuthenticated: boolean;
    hasAcceptedTerms: boolean;
    isAuthenticating: boolean;
    authError: string | null;
    user: AuthUserInfo | null;

    // Votes submitted from this tab whose on-chain outcome the page has not
    // re-read yet, keyed by `voteInFlightKey`.
    votesInFlight: ReadonlySet<string>;

    // Wallet actions
    init: (options?: {
        targetWalletId?: string;
    }) => Promise<NearConnector | undefined>;
    connect: (
        walletId?: string,
        onboardingPage?: "/" | "/create",
    ) => Promise<void>;
    disconnect: () => Promise<void>;

    // Auth actions
    acceptTerms: () => Promise<void>;
    checkAuth: () => Promise<void>;
    clearError: () => void;

    // Transaction actions (require full auth)
    signMessage: (
        message: string,
    ) => Promise<{ signatureData: SignedMessage; signedData: string }>;
    signAndSendDelegateAction: (
        treasuryId: string,
        params: SignDelegateActionsParams,
        storageBytes: Big,
        proposalType?: string,
        addressBookPayment?: boolean,
    ) => Promise<number[]>;
    createProposal: (params: CreateProposalParams) => Promise<number[]>;
    voteProposals: (treasuryId: string, votes: Vote[]) => Promise<void>;
}

// Helper to check if fully authenticated
const isFullyAuthenticated = (state: NearStore): boolean => {
    return (
        state.isAuthenticated &&
        state.hasAcceptedTerms &&
        !!state.walletAccountId
    );
};

/**
 * The backend accepted the relay but could not confirm it within the request
 * window (`202`). Hold the caller until the outcome arrives over the
 * treasury's event stream, showing the user that the transaction is still
 * being confirmed rather than an error.
 */
async function awaitRelayConfirmation(
    treasuryId: string,
    submission: RelaySubmissionStatus,
): Promise<RelayDelegateActionResponse> {
    const messages = getNearStoreMessages();
    trackEvent("relay_submission_pending", { treasury_id: treasuryId });
    const toastId = toast.loading(messages.confirmingTransaction, {
        description: messages.confirmingTransactionBody,
    });
    try {
        const status = await awaitRelaySubmission(
            treasuryId,
            submission.submissionId,
        );
        if (status.state === "succeeded") {
            return {
                success: true,
                proposalIds: status.proposalIds,
                txHash: status.txHash ?? "",
            };
        }
        throw new RelaySubmissionFailedError(
            status.error ?? {
                code: "TX_STATUS_UNKNOWN",
                funds_state: "unknown",
                retryable: false,
                details: { tx_hash: status.txHash },
            },
            status.submissionId,
        );
    } finally {
        toast.dismiss(toastId);
    }
}

/**
 * Tell the user why their action failed. Declining in the wallet keeps its
 * own message; every other failure gets copy chosen by the backend's error
 * code, plus a link to the requests list when the outcome is still unknown.
 */
function showActionError(error: unknown, treasuryId: string): void {
    const appError = toAppError(error);
    markShownToUser(error);
    if (appError.code === "WALLET_REJECTED") {
        toast.error(getNearStoreMessages().transactionNotApproved);
        return;
    }
    trackEvent("transaction_failed", {
        code: appError.code,
        funds_state: appError.fundsState,
        reason: appError.reason,
    });

    const action = appErrorAction(appError, treasuryId);
    const copy = getAppErrorCopy(appError, action);
    if (appError.requestId) {
        console.error(
            `Action failed (request ${appError.requestId})`,
            appError,
        );
    }
    toast.error(copy.title, {
        description: copy.body,
        duration: 15000,
        action:
            action && copy.actionLabel
                ? {
                      label: copy.actionLabel,
                      onClick: () => window.open(action.href),
                  }
                : undefined,
        // The CTA sits on its own line under the message, aligned with the
        // text (icon width + gap), rather than squeezed beside it.
        classNames: action
            ? {
                  toast: "flex-wrap",
                  actionButton:
                      "!basis-full !shrink !ml-[22px] !mt-1 !px-0 !bg-transparent !text-foreground underline underline-offset-2 hover:!bg-transparent !border-0",
              }
            : undefined,
    });
}

const voteInFlightKey = (treasuryId: string, proposalId: number) =>
    `${treasuryId}/${proposalId}`;

function setVotesInFlight(keys: string[], inFlight: boolean): void {
    useNearStore.setState(({ votesInFlight }) => {
        const next = new Set(votesInFlight);
        for (const key of keys) {
            if (inFlight) next.add(key);
            else next.delete(key);
        }
        return { votesInFlight: next };
    });
}

export const useIsVoteInFlight = (
    treasuryId: string | null | undefined,
    proposalIds: readonly number[],
) =>
    useNearStore(({ votesInFlight }) =>
        proposalIds.some((id) =>
            votesInFlight.has(voteInFlightKey(treasuryId ?? "", id)),
        ),
    );

// The backend caches a proposal for 5 s and may still be waiting on the vote's
// receipt when the page loses its response, so one read right away can miss a
// vote that did land.
const VOTE_LANDED_POLL_MS = 2000;
const VOTE_LANDED_POLLS = 4;
// A stalled read must not hold the vote lock or the error back for long.
const VOTE_LANDED_READ_TIMEOUT_MS = 2000;

async function votesLanded(
    treasuryId: string,
    accountId: string,
    votes: Vote[],
): Promise<boolean> {
    for (let poll = 0; poll < VOTE_LANDED_POLLS; poll++) {
        await new Promise((resolve) =>
            setTimeout(resolve, VOTE_LANDED_POLL_MS),
        );
        const proposals = await Promise.all(
            votes.map((vote) =>
                getProposal(
                    treasuryId,
                    vote.proposalId.toString(),
                    VOTE_LANDED_READ_TIMEOUT_MS,
                ),
            ),
        );
        // All votes ride in one receipt, so they land or fail together.
        if (proposals.every((p, i) => p?.votes[accountId] === votes[i].vote)) {
            return true;
        }
        // Closed without our vote: nothing more is coming.
        if (
            proposals.some(
                (p, i) =>
                    p &&
                    p.status !== "InProgress" &&
                    p.votes[accountId] !== votes[i].vote,
            )
        ) {
            return false;
        }
    }
    return false;
}

export const useNearStore = create<NearStore>((set, get) => ({
    // Wallet state
    connector: null,
    connectorExcludeKey: null,
    walletAccountId: null,
    isInitializing: true,

    // Auth state
    isAuthenticated: false,
    hasAcceptedTerms: false,
    isAuthenticating: false,
    authError: null,
    user: null,

    votesInFlight: new Set(),

    init: async (options) => {
        const { connector, connectorExcludeKey } = get();

        // On a bare init() (app bootstrap / auth check, e.g. after a page
        // reload) restore the previously forced direct-trigger wallet from our
        // dedicated key, so the rebuilt connector still includes it and
        // `connector.wallet()` can resolve the session. Explicit connect() calls
        // pass an options object and control the target themselves.
        const persistedTarget =
            typeof window !== "undefined"
                ? window.localStorage.getItem(TARGET_WALLET_STORAGE_KEY)
                : null;
        const restoredTarget =
            persistedTarget && isDirectTriggerWallet(persistedTarget)
                ? persistedTarget
                : undefined;
        const targetWalletId =
            options === undefined ? restoredTarget : options.targetWalletId;

        // Only the generic "NEAR" path (no forced wallet) excludes the
        // direct-trigger wallets from the selector popup. Forcing a specific
        // wallet (Ledger / EIP-712) excludes nothing.
        const excludedWallets = targetWalletId
            ? []
            : [...DIRECT_TRIGGER_WALLET_IDS];
        const excludeKey = excludedWallets.join(",");

        // Reuse the existing connector when its exclusion set already matches
        // what we need, or when no specific wallet is targeted.
        if (
            connector &&
            (targetWalletId === undefined || connectorExcludeKey === excludeKey)
        ) {
            // The Passkey wallet is registered programmatically (Trezu-local
            // manifest), not via the shared near-connect manifest — a reused
            // connector may predate the passkey target, so register here too
            // (registerWallet dedupes by id).
            if (targetWalletId === WALLET_IDS.PASSKEY) {
                await ensurePasskeyWallet(connector);
            }
            return connector;
        }

        let newConnector = null;

        ensureBluetoothIframePermission();

        try {
            newConnector = new NearConnector({
                network: "mainnet",
                footerBranding: {
                    icon: "/favicon_dark.svg",
                    link: APP_WALLET_SETUP_URL ?? "https://wallet.near.org",
                    linkText: "Need a wallet?",
                    heading: "More wallets coming soon",
                },
                features: {
                    signDelegateActions: true,
                    resolveAuth: true,
                },
                excludedWallets,
                walletConnect: getWalletConnectClient(),
            });
        } catch (err) {
            set({ isInitializing: false });
            return;
        }

        // Handle wallet sign out - reset all auth state
        newConnector.on("wallet:signOut", () => {
            set({
                walletAccountId: null,
                isAuthenticated: false,
                hasAcceptedTerms: false,
                isAuthenticating: false,
                user: null,
                authError: null,
            });
            posthog.reset();
        });

        // Login is driven explicitly in `connect()` via NEP-641 `resolveAuth`,
        // so no sign-in event handlers are needed here.

        // Passkey ships as a Trezu-hosted executor with a programmatic
        // manifest (see lib/passkey-wallet.ts); only register it when the
        // passkey flow is targeted so it never shows up in the generic
        // NEAR-wallets popup (registered wallets bypass excludedWallets).
        if (targetWalletId === WALLET_IDS.PASSKEY) {
            await ensurePasskeyWallet(newConnector);
        }

        set({
            connector: newConnector,
            connectorExcludeKey: excludeKey,
        });
        set({ isInitializing: false });
        return newConnector;
    },

    connect: async (walletId?: string, onboardingPage?: "/" | "/create") => {
        const { init } = get();
        const newConnector = await init({ targetWalletId: walletId });
        if (!newConnector) {
            throw new Error("Failed to initialize connector");
        }

        set({ isAuthenticating: true, authError: null });

        try {
            // 1. Backend issues a unique payload to authorize.
            const { payload } = await getAuthChallenge();

            // 2. Let the user pick a wallet (filtered to NEP-641-capable ones)
            //    and remember it so later `connector.wallet()` calls resolve it.
            const selectedWalletId =
                walletId ??
                (await newConnector.selectWallet({
                    features: { resolveAuth: true },
                }));
            if (typeof window !== "undefined") {
                window.localStorage.setItem(
                    SELECTED_WALLET_STORAGE_KEY,
                    selectedWalletId,
                );
                // Persist direct-trigger wallets under our own key so the
                // connector is rebuilt including them after a reload. Clear it
                // for generic NEAR wallets, which need no special inclusion.
                if (isDirectTriggerWallet(selectedWalletId)) {
                    window.localStorage.setItem(
                        TARGET_WALLET_STORAGE_KEY,
                        selectedWalletId,
                    );
                } else {
                    window.localStorage.removeItem(TARGET_WALLET_STORAGE_KEY);
                }
            }
            const wallet = await newConnector.wallet(selectedWalletId);

            trackEvent("wallet-selected", {
                wallet_id: wallet.manifest.id,
                wallet_name: wallet.manifest.name,
            });

            // 3. NEP-641 PROVE_OWNERSHIP: sign in and authorize in one gesture.
            //    Produces an authorization blob the backend resolves on-chain.
            const { accountId, authorization } = await wallet.resolveAuth!({
                network: "mainnet",
                purpose: LOGIN_PURPOSE,
                recipient: LOGIN_RECIPIENT,
                payload,
            });

            // 4. Backend verifies the authorization and opens a session.
            const loginResponse = await authLogin({ accountId, authorization });

            set({
                walletAccountId: accountId,
                isAuthenticated: true,
                hasAcceptedTerms: loginResponse.termsAccepted,
                user: {
                    accountId: loginResponse.accountId,
                    termsAccepted: loginResponse.termsAccepted,
                    hasAcceptedV1Terms:
                        loginResponse.hasAcceptedV1Terms ?? false,
                },
                isAuthenticating: false,
            });
            posthog.identify(loginResponse.accountId, {
                account_id: loginResponse.accountId,
            });
            trackEvent("wallet_connection_completed", {
                source: "resolve-auth",
                account_id: loginResponse.accountId,
            });
            if (onboardingPage) {
                trackEvent("onboarding_login_completed", {
                    page: onboardingPage,
                    account_id: loginResponse.accountId,
                });
            }
        } catch (error) {
            if (!isUserRejection(error)) {
                reportError(error, "Authentication failed", {
                    code: "FE_WALLET_AUTH_FAILED",
                });
            } else {
                console.error("Authentication failed:", error);
            }
            set({
                isAuthenticating: false,
                authError:
                    error instanceof Error
                        ? error.message
                        : "Authentication failed",
            });
        }
    },

    disconnect: async () => {
        const { connector } = get();

        // Logout from backend first, then drop local auth state.
        try {
            await authLogout();
        } catch (error) {
            console.error("Logout error:", error);
        }

        // Reset auth state
        set({
            walletAccountId: null,
            isAuthenticated: false,
            hasAcceptedTerms: false,
            isAuthenticating: false,
            user: null,
            authError: null,
        });
        posthog.reset();

        // Forget the persisted direct-trigger wallet so the next reload doesn't
        // restore a stale target.
        if (typeof window !== "undefined") {
            window.localStorage.removeItem(TARGET_WALLET_STORAGE_KEY);
        }

        // Disconnect wallet
        if (connector) {
            await connector.disconnect();
        }
    },

    acceptTerms: async () => {
        try {
            await apiAcceptTerms();
            set({ hasAcceptedTerms: true });
            const user = get().user;
            if (user) {
                set({
                    user: {
                        ...user,
                        termsAccepted: true,
                    },
                });
            }
            trackEvent("wallet_connection_completed", {
                source: "terms-accepted",
                account_id: get().walletAccountId ?? undefined,
            });
        } catch (error) {
            console.error("Failed to accept terms:", error);
            throw error;
        }
    },

    checkAuth: async () => {
        try {
            const user = await getAuthMe();
            if (user) {
                // Verify the wallet connector still has accounts (e.g. localStorage wasn't cleared).
                // If wallet state is gone, the session cookie is useless — log out.
                const { connector, init } = get();
                const conn = connector ?? (await init());
                let walletValid = false;
                if (conn) {
                    try {
                        await conn.wallet();
                        walletValid = true;
                    } catch {
                        // Wallet has no accounts — localStorage was likely cleared
                    }
                }

                if (!walletValid) {
                    try {
                        await authLogout();
                    } catch {
                        // ignore logout errors
                    }
                    set({
                        isAuthenticated: false,
                        hasAcceptedTerms: false,
                        user: null,
                        walletAccountId: null,
                    });
                    return;
                }

                set({
                    isAuthenticated: true,
                    hasAcceptedTerms: user.termsAccepted,
                    user: {
                        ...user,
                        hasAcceptedV1Terms: user.hasAcceptedV1Terms ?? false,
                    },
                    walletAccountId: user.accountId,
                });
                posthog.identify(user.accountId, {
                    account_id: user.accountId,
                });
            } else {
                set({
                    isAuthenticated: false,
                    hasAcceptedTerms: false,
                    user: null,
                    walletAccountId: null,
                });
            }
        } catch (error) {
            set({
                isAuthenticated: false,
                hasAcceptedTerms: false,
                user: null,
                walletAccountId: null,
            });
        }
    },

    clearError: () => {
        set({ authError: null });
    },

    signMessage: async (message: string) => {
        const state = get();
        if (!isFullyAuthenticated(state)) {
            throw new Error(
                "Not authorized. Please connect wallet and accept terms.",
            );
        }
        if (!state.connector) {
            throw new Error("Connector not initialized");
        }
        const wallet = await state.connector.wallet();
        const signatureData = await wallet.signMessage({
            message,
            recipient: "",
            nonce: new Uint8Array(),
        });
        return { signatureData, signedData: message };
    },

    signAndSendDelegateAction: async (
        treasuryId: string,
        params: SignDelegateActionsParams,
        storageBytes: Big,
        proposalType?: string,
        addressBookPayment?: boolean,
    ): Promise<number[]> => {
        const state = get();
        if (!isFullyAuthenticated(state)) {
            throw new Error(
                "Not authorized. Please connect wallet and accept terms.",
            );
        }
        if (!state.connector) {
            throw new Error("Connector not initialized");
        }
        const wallet = await state.connector.wallet();
        const result = await wallet.signDelegateActions(params);

        // Relay each signed delegate action to the backend for gas-sponsored submission.
        // proposalType is only passed for the first action (the actual proposal/vote);
        // subsequent actions are helper calls like storage_deposit.
        const proposalIds: number[] = [];
        for (let i = 0; i < result.signedDelegateActions.length; i++) {
            const relayResult = await relayDelegateAction(
                treasuryId,
                result.signedDelegateActions[i],
                storageBytes,
                i === 0 ? proposalType : undefined,
                i === 0 ? addressBookPayment : undefined,
            );
            const relayResponse =
                relayResult.status === "confirmed"
                    ? relayResult.response
                    : await awaitRelayConfirmation(
                          treasuryId,
                          relayResult.submission,
                      );
            if (relayResponse.proposalIds) {
                proposalIds.push(...relayResponse.proposalIds);
            }
        }

        return proposalIds;
    },

    createProposal: async (params: CreateProposalParams) => {
        const state = get();
        if (!isFullyAuthenticated(state)) {
            toast.error(getNearStoreMessages().connectAndAcceptTerms);
            throw new Error(
                "Not authorized. Please connect wallet and accept terms.",
            );
        }
        if (!state.connector) {
            throw new Error("Connector not initialized");
        }

        const gas = "270000000000000";

        let storageBytes: Big;
        try {
            const estimated = await estimateProposalStorage(
                state.walletAccountId ?? "",
                params.proposal,
            );
            storageBytes = Big(estimated + 50);
        } catch (e) {
            console.error("Failed to estimate vote storage:", e);
            storageBytes = FALLBACK_PROPOSAL_STORAGE_BYTES;
        }

        const proposalTransaction = {
            receiverId: params.treasuryId,
            actions: [
                {
                    type: "FunctionCall",
                    params: {
                        methodName: "add_proposal",
                        args: {
                            proposal: params.proposal,
                        },
                        gas,
                        deposit: params.proposalBond,
                    },
                } as ConnectorAction,
            ],
        };

        const transactions = [
            proposalTransaction,
            ...(params.additionalTransactions || []),
        ];

        const delegateActions = transactions.map((t) => ({
            receiverId: t.receiverId,
            actions: t.actions,
        }));

        try {
            return await get().signAndSendDelegateAction(
                params.treasuryId,
                { delegateActions, network: "mainnet" },
                storageBytes,
                params.proposalType,
                params.addressBookPayment,
            );
        } catch (error) {
            if (!isUserRejection(error)) {
                reportError(error, "Failed to create proposal", {
                    code: "FE_WALLET_SIGN_FAILED",
                    priority: "p1",
                });
            } else {
                console.error("Failed to create proposal:", error);
            }
            showActionError(error, params.treasuryId);
            throw error;
        }
    },

    voteProposals: async (treasuryId: string, votes: Vote[]) => {
        const state = get();
        if (!isFullyAuthenticated(state)) {
            toast.error(getNearStoreMessages().connectAndAcceptTerms);
            throw new Error(
                "Not authorized. Please connect wallet and accept terms.",
            );
        }

        const { signAndSendDelegateAction } = get();

        let voteStorageBytes: Big;
        try {
            const estimations = await Promise.all(
                votes.map((vote) =>
                    estimateVoteStorage(
                        state.walletAccountId ?? "",
                        vote.proposal,
                        `Vote${vote.vote}`,
                    ),
                ),
            );
            voteStorageBytes = estimations.reduce(
                (sum, bytes) => sum.add(bytes + 10),
                Big(0),
            );
        } catch (e) {
            console.error("Failed to estimate vote storage:", e);
            voteStorageBytes = FALLBACK_VOTE_STORAGE_BYTES.mul(votes.length);
        }

        const voteGas = distributeVoteGas(
            votes.map((vote) => vote.proposal.kind),
        );
        const votesActions = votes.map((vote, index) => ({
            type: "FunctionCall",
            params: {
                methodName: "act_proposal",
                args: {
                    id: vote.proposalId,
                    action: `Vote${vote.vote}`,
                    proposal: vote.proposal.kind,
                },
                gas: voteGas[index],
                deposit: "0",
            },
        }));

        const delegateActions = [
            {
                receiverId: treasuryId,
                actions: votesActions as ConnectorAction[],
            },
        ];

        try {
            await signAndSendDelegateAction(
                treasuryId,
                { delegateActions, network: "mainnet" },
                voteStorageBytes,
                "vote",
            );
        } catch (error) {
            // A failed relay call does not mean a failed vote: the response
            // can be lost (mobile network drop, timeout) after the backend
            // already submitted it. Only the chain can tell.
            const { fundsState } = toAppError(error);
            const mayHaveLanded =
                fundsState !== "not_sent" && fundsState !== "failed_onchain";
            const landed =
                mayHaveLanded &&
                (await votesLanded(
                    treasuryId,
                    state.walletAccountId ?? "",
                    votes,
                ));
            if (!landed) {
                if (!isUserRejection(error)) {
                    reportError(error, "Failed to vote proposals", {
                        code: "FE_WALLET_SIGN_FAILED",
                        priority: "p1",
                    });
                } else {
                    console.error("Failed to vote proposals:", error);
                }
                showActionError(error, treasuryId);
                throw error;
            }
            // The vote landed. The http interceptor already recorded the lost
            // response.
        }
        trackEvent("proposal-voted", {
            vote: votes[0]?.vote.toLowerCase(),
            proposals_count: votes.length,
            treasury_id: treasuryId,
        });
    },
}));

// Convenience hook matching your existing API
export const useNear = () => {
    const {
        connector,
        walletAccountId,
        isInitializing,
        isAuthenticated,
        hasAcceptedTerms,
        isAuthenticating,
        authError,
        user,
        connect,
        disconnect,
        acceptTerms,
        checkAuth,
        clearError,
        signMessage,
        createProposal: storeCreateProposal,
        voteProposals: storeVoteProposals,
    } = useNearStore();

    const queryClient = useQueryClient();

    // accountId is only available when fully authenticated (connected + auth + terms accepted)
    const accountId =
        isAuthenticated && hasAcceptedTerms ? walletAccountId : null;
    const disconnectAndClearSession = async () => {
        // Logout + reset auth state first, then clear the cached session data.
        await disconnect();
        await clearSessionQueries(queryClient);
    };

    const createProposal = async (
        toastMessage: string,
        params: CreateProposalParams,
        showToast: boolean = true,
    ) => {
        const proposalIds = await storeCreateProposal(params);
        // Nudge the backend about the new proposal (fire-and-forget): it
        // re-fetches from chain RPC and projects it, so history reflects the
        // proposal seconds after submission instead of at indexer speed. The
        // relay reports the created ids; if it didn't, fall back to the DAO's
        // counter minus one.
        if (proposalIds.length > 0) {
            for (const id of proposalIds) {
                refreshProposal(params.treasuryId, id);
            }
        } else {
            void getLastProposalId(params.treasuryId)
                .then((count) => refreshProposal(params.treasuryId, count - 1))
                .catch(() => {});
        }
        // Signal the onboarding flow that a payment request was just made so it
        // can poll for it while the backend indexer catches up.
        if (params.proposalType === "payment") {
            markPaymentPending(params.treasuryId, queryClient);
        }
        // Invalidate queries after delay
        await new Promise((resolve) => setTimeout(resolve, 2000));
        const promises = [
            queryClient.invalidateQueries({
                queryKey: ["proposals", params.treasuryId],
                refetchType: "all",
            }),
            queryClient.invalidateQueries({
                queryKey: ["proposal", params.treasuryId],
            }),
        ];
        await Promise.all(promises);

        // Show toast after invalidation
        if (showToast) {
            toast.success(toastMessage, {
                duration: 10000,
                action: {
                    label: getNearStoreMessages().viewRequest,
                    onClick: () =>
                        window.open(
                            `/${params.treasuryId}/requests?tab=InProgress`,
                        ),
                },
                classNames: {
                    toast: "!p-2 !px-4",
                    actionButton:
                        "!bg-transparent !text-foreground hover:!bg-muted !border-0",
                    title: "!border-r !border-r-border !pr-4",
                },
            });
        }
    };

    const voteProposals = async (treasuryId: string, votes: Vote[]) => {
        // Voting stays locked until the page shows the vote's real outcome,
        // so a slow or lost response cannot invite a second vote.
        const inFlightKeys = votes.map((vote) =>
            voteInFlightKey(treasuryId, vote.proposalId),
        );
        setVotesInFlight(inFlightKeys, true);
        try {
            await storeVoteProposals(treasuryId, votes);
            // An approving vote may have just executed the proposal — nudge the
            // backend (fire-and-forget) so the pending payment/exchange row
            // appears in history before the indexer catches up.
            for (const vote of votes) {
                refreshProposal(treasuryId, vote.proposalId);
            }
            // Invalidate queries after delay and show toast simultaneously
            await new Promise((resolve) => setTimeout(resolve, 2000));

            // Show toast at the same time as UI updates
            const toastAction =
                votes.length === 1 && votes[0].vote !== "Remove"
                    ? {
                          label: getNearStoreMessages().viewRequest,
                          onClick: () =>
                              window.open(
                                  `/${treasuryId}/requests/${votes[0].proposalId}`,
                              ),
                      }
                    : undefined;
            const messages = getNearStoreMessages();
            const text =
                votes.length === 1 && votes[0].vote === "Remove"
                    ? messages.proposalRemoved
                    : votes.length > 1
                      ? messages.votesSubmitted
                      : messages.voteSubmitted;
            toast.success(text, {
                duration: 10000,
                action: toastAction,
                classNames: {
                    toast: "!p-2 !px-4",
                    actionButton: cn(
                        !toastAction ? "!hidden" : "",
                        "!bg-transparent !text-foreground hover:!bg-muted !border-0",
                    ),
                    title: cn(
                        toastAction
                            ? "!border-r !border-r-border !pr-4"
                            : "!pr-0",
                    ),
                },
            });
        } finally {
            // The vote buttons read no transaction, so a slow lookup must not
            // hold the lock.
            for (const vote of votes) {
                void queryClient.invalidateQueries({
                    queryKey: [
                        "proposal-transaction",
                        treasuryId,
                        vote.proposalId,
                    ],
                });
            }
            // Success or not, the page (by proposal) and the requests list
            // show what is on-chain now. Lists off screen refetch when shown,
            // so they don't hold the lock.
            await Promise.all([
                queryClient.invalidateQueries({
                    queryKey: ["proposals", treasuryId],
                }),
                ...votes.map((vote) =>
                    queryClient.invalidateQueries({
                        queryKey: [
                            "proposal",
                            treasuryId,
                            vote.proposalId.toString(),
                        ],
                    }),
                ),
            ]);
            setVotesInFlight(inFlightKeys, false);
        }

        // Run policy-related invalidations in background
        (async () => {
            await queryClient.invalidateQueries({
                queryKey: ["treasuryPolicy", treasuryId],
            });
            await queryClient.invalidateQueries({
                queryKey: ["treasuryConfig", treasuryId],
            });
            await queryClient.invalidateQueries({
                queryKey: ["userTreasuries", accountId],
            });

            const policyKinds: ProposalPermissionKind[] = [
                "policy",
                "policy_add_or_update_role",
                "policy_remove_role",
                "policy_update_default_vote_policy",
                "policy_update_parameters",
                "add_member_to_role",
                "remove_member_from_role",
            ];
            const hasPolicyVote = votes.some((v) => {
                const kind = getKindFromProposal(v.proposal.kind);
                return kind && policyKinds.includes(kind);
            });
            if (hasPolicyVote) {
                await markDaoDirty(treasuryId);
            }
        })();
    };

    return {
        connector,
        accountId,
        walletAccountId,
        isInitializing,
        isAuthenticated,
        hasAcceptedTerms,
        isAuthenticating,
        authError,
        user,
        connect,
        disconnect: disconnectAndClearSession,
        acceptTerms,
        checkAuth,
        clearError,
        signMessage,
        createProposal,
        voteProposals,
    };
};
