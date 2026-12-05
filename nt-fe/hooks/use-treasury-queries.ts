import {
    useMutation,
    useQuery,
    useQueryClient,
    keepPreviousData,
} from "@tanstack/react-query";
import { useCallback, useEffect, useState } from "react";
import {
    getUserTreasuries,
    getTreasuryConfig,
    getBalanceChart,
    BalanceChartRequest,
    getTreasuryPolicy,
    getStorageDepositIsRegistered,
    getBatchStorageDepositIsRegistered,
    getTokenMetadata,
    getPopularAssetsByActivity,
    getLockupPool,
    getProfile,
    StorageDepositRequest,
    getBatchPayment,
    checkHandleUnused,
    checkAccountExists,
    searchIntentsTokens,
    SearchTokensParams,
    getRecentActivity,
    getRecentActivityRecipients,
    getRecentActivityRow,
    getRecentActivitySenders,
    getConfidentialHistoryRefreshStatus,
    getExportHistory,
    refreshConfidentialHistory,
} from "@/lib/api";
import { useTreasury } from "./use-treasury";
import { useAssets } from "./use-assets";
import { availableBalance } from "@/lib/balance";
import { NEAR_NETWORK_ID } from "@/constants/network-ids";

/**
 * Query hook to get user's treasuries with config data
 * Requires Near instance for blockchain queries
 */
export function useUserTreasuries(accountId: string | null | undefined) {
    return useUserTreasuriesWithOptions(accountId, { includeHidden: false });
}

export function useUserTreasuriesWithOptions(
    accountId: string | null | undefined,
    options?: { includeHidden?: boolean },
) {
    return useQuery({
        queryKey: [
            "userTreasuries",
            accountId,
            options?.includeHidden ?? false,
        ],
        queryFn: () =>
            getUserTreasuries(accountId!, {
                includeHidden: options?.includeHidden ?? false,
            }),
        enabled: !!accountId,
        staleTime: 10 * 1000, // 10 seconds
        retry: 3,
        retryDelay: (attempt) => Math.min(1000 * 2 ** attempt, 30_000),
    });
}

/**
 * Query hook to get a single treasury's config data
 * Fetches directly from the treasury contract via backend
 */
export function useTreasuryConfig(
    treasuryId: string | null | undefined,
    before: string | null | undefined = null,
) {
    return useQuery({
        queryKey: ["treasuryConfig", treasuryId, before],
        queryFn: () => getTreasuryConfig(treasuryId!, before),
        enabled: !!treasuryId,
        staleTime: 1000 * 60 * 5, // 5 minutes
    });
}

/**
 * Query hook to get balance chart data with USD values
 * Fetches historical balance snapshots at specified intervals
 * Supports filtering by specific tokens or all tokens
 */
export function useBalanceChart(params: BalanceChartRequest | null) {
    return useQuery({
        queryKey: [
            "balanceChart",
            params?.accountId,
            params?.startTime,
            params?.endTime,
            params?.interval,
            params?.tokenIds,
        ],
        queryFn: () => getBalanceChart(params!),
        enabled: !!params?.accountId,
        staleTime: 1000 * 30, // 5 seconds (balance chart changes frequently)
        placeholderData: keepPreviousData, // Show previous data while fetching new query key to avoid loading flicker
        retry: 3,
        retryDelay: (attempt) => Math.min(1000 * 2 ** attempt, 30_000),
    });
}

/**
 * Query hook to get balance for a single token
 * Fetches current balance from blockchain via backend
 * Supports both NEAR and FT tokens
 */
export function useTokenBalance(
    accountId: string | null | undefined,
    tokenId: string | null | undefined,
) {
    const { data: assets, ...rest } = useAssets(accountId);
    const balance = assets?.tokens.find(
        (asset) =>
            asset.contractId === tokenId ||
            (tokenId?.toLowerCase() === NEAR_NETWORK_ID &&
                asset.contractId == null &&
                asset.residency === "Near"),
    )?.balance;

    return {
        data: balance ? availableBalance(balance!) : "0",
    };
}

/**
 * Query hook to get treasury policy including roles, permissions, and approval settings
 * Fetches from backend which queries the treasury contract and caches the result
 */
export function useTreasuryPolicy(
    treasuryId: string | null | undefined,
    before: string | null | undefined = null,
) {
    return useQuery({
        queryKey: ["treasuryPolicy", treasuryId, before],
        queryFn: () => getTreasuryPolicy(treasuryId!, before),
        enabled: !!treasuryId,
        staleTime: 1000 * 60 * 10, // 10 minutes (policies don't change frequently)
        retry: 3,
        retryDelay: (attempt) => Math.min(1000 * 2 ** attempt, 30_000),
    });
}

/**
 * Query hook to get storage deposit for an account on a specific token contract
 * Returns the storage deposit amount required for the account to hold the token
 * Useful for determining if storage deposit is needed before token transfers
 */
export function useStorageDepositIsRegistered(
    accountId: string | null | undefined,
    tokenId: string | null | undefined,
    enabled: boolean = true,
) {
    return useQuery({
        queryKey: ["storageDepositIsRegistered", accountId, tokenId],
        queryFn: () => getStorageDepositIsRegistered(accountId!, tokenId!),
        enabled: enabled && !!accountId && !!tokenId,
        staleTime: 1000 * 60 * 5, // 5 minutes (storage deposits don't change frequently)
    });
}

/**
 * Query hook to get storage deposit registration status for multiple account-token pairs in a single batch request
 * More efficient than making individual requests for each pair
 * Re-uses individual cache entries on the backend rather than caching the full batch query
 */
export function useBatchStorageDepositIsRegistered(
    requests: StorageDepositRequest[],
) {
    return useQuery({
        queryKey: ["batchStorageDepositIsRegistered", requests],
        queryFn: () => getBatchStorageDepositIsRegistered(requests),
        enabled: requests.length > 0,
        staleTime: 1000 * 60 * 5, // 5 minutes (storage deposits don't change frequently)
    });
}

/**
 * Query hook to get token metadata (name, symbol, decimals, icon, price, blockchain, chain_name)
 * Fetches from backend which enriches data from bridge and external price APIs
 * Supports both NEAR and cross-chain tokens
 */
export function useToken(
    tokenId: string | null | undefined,
    options?: { nearFt?: boolean },
) {
    return useQuery({
        queryKey: ["tokenMetadata", tokenId, options?.nearFt ?? false],
        queryFn: () => getTokenMetadata(tokenId!, options),
        enabled: !!tokenId,
        staleTime: 1000 * 60 * 5, // 5 minutes (token metadata and price)
    });
}

export function usePopularAssetsByActivity(enabled: boolean = true) {
    return useQuery({
        queryKey: ["popularAssetsByActivity"],
        queryFn: () => getPopularAssetsByActivity(),
        enabled,
        staleTime: 1000 * 60 * 5,
    });
}

/**
 * Query hook to get staking pool account ID for a lockup contract
 * Fetches from backend which queries the lockup contract on the blockchain
 * Returns the pool account ID if the lockup contract has a staking pool registered
 */
export function useLockupPool(accountId: string | null | undefined) {
    return useQuery({
        queryKey: ["lockupPool", accountId],
        queryFn: () => getLockupPool(accountId!),
        enabled: !!accountId,
        staleTime: 1000 * 60 * 10, // 10 minutes (lockup pool associations don't change frequently)
    });
}

/**
 * Query hook to get profile data from NEAR Social for a single account
 * Fetches profile information including name, image, description, etc.
 * Data is cached on the backend from social.near contract
 */
export function useProfile(accountId: string | null | undefined) {
    const { treasuryId, isGuestTreasury } = useTreasury();
    return useQuery({
        queryKey: ["profile", accountId, treasuryId, isGuestTreasury],
        queryFn: () => getProfile(accountId!, treasuryId),
        enabled: !!accountId,
        staleTime: 1000 * 60 * 10, // 10 minutes (profile data doesn't change frequently)
    });
}

/**
 * Query hook to get batch payment details by batch ID
 * Fetches from backend which queries the batch payment contract and caches the result
 * Returns batch payment info including token, submitter, status, and list of payments
 * @param refetchInterval - Optional interval in ms to refetch data (e.g., when waiting for payment status updates)
 */
export function useBatchPayment(
    batchId: string | null | undefined,
    refetchInterval?: number | false,
    /** Bulk-payment contract the proposal called (see BatchPaymentRequestData). */
    contractId?: string,
) {
    return useQuery({
        queryKey: ["batchPayment", contractId ?? null, batchId],
        queryFn: () => getBatchPayment(batchId!, contractId),
        enabled: !!batchId,
        staleTime: 1000 * 60 * 5, // 5 minutes (batch payment data doesn't change frequently once created)
        refetchInterval, // Enable interval refetching if provided
    });
}

/**
 * Query hook to check if a treasury handle (account name) is available
 * Validates that the account doesn't already exist on the blockchain
 * Returns is_valid: true if the handle is available, false if already taken
 */
export function useCheckHandleUnused(treasuryId: string | null | undefined) {
    return useQuery({
        queryKey: ["checkHandleUnused", treasuryId],
        queryFn: () => checkHandleUnused(treasuryId!),
        enabled: !!treasuryId && treasuryId.length > 0,
        staleTime: 1000 * 60, // 1 minute (handle availability can change)
        retry: false, // Don't retry on failure
    });
}

/**
 * Query hook to check if any account ID exists on NEAR blockchain
 * Works with any account ID, not limited to sputnik-dao accounts
 * Returns exists: true if the account exists, false otherwise
 */
export function useCheckAccountExists(accountId: string | null | undefined) {
    return useQuery({
        queryKey: ["checkAccountExists", accountId],
        queryFn: () => checkAccountExists(accountId!),
        enabled: !!accountId && accountId.length > 0,
        staleTime: 1000 * 60, // 1 minute (account existence can change)
        retry: false, // Don't retry on failure
    });
}

/**
 * Query hook to search for intents tokens by symbol or name with network information
 * Matches tokens and their network deployments for cross-chain swap proposals
 *
 * @param params - Search parameters
 * @param params.tokenIn - Token symbol or name for input token (e.g., "USDC")
 * @param params.tokenOut - Token symbol or name for output token (e.g., "NEAR")
 * @param params.intentsTokenContractId - Contract ID to match for tokenIn network deployment
 * @param params.destinationNetwork - Chain ID to match for tokenOut network (e.g., "near", "eth")
 * @returns Object with tokenIn and tokenOut metadata including defuse asset IDs and network info
 */
export function useSearchIntentsTokens(
    params: SearchTokensParams,
    enabled: boolean = true,
) {
    const hasParams = !!(params.tokenIn || params.tokenOut);

    return useQuery({
        queryKey: ["searchIntentsTokens", params],
        queryFn: () => searchIntentsTokens(params),
        enabled: enabled && hasParams,
        staleTime: 1000 * 60 * 10, // 10 minutes (token metadata doesn't change frequently)
    });
}

/**
 * Query hook to get recent activity for an account
 * Fetches enriched transaction history with token metadata included
 * Returns list of transactions with amounts, counterparties, and metadata
 */
export function useRecentActivity(
    accountId: string | null | undefined,
    limit: number = 10,
    offset: number = 0,
    minUsdValue?: number,
    transactionType?: string,
    tokenSymbol?: string,
    tokenSymbolNot?: string,
    txHash?: string,
    fromAccount?: string[],
    fromAccountNot?: string[],
    toAccount?: string[],
    toAccountNot?: string[],
    startDate?: string,
    endDate?: string,
) {
    return useQuery({
        queryKey: [
            "recentActivity",
            accountId,
            limit,
            offset,
            minUsdValue,
            transactionType,
            tokenSymbol,
            tokenSymbolNot,
            txHash,
            fromAccount,
            fromAccountNot,
            toAccount,
            toAccountNot,
            startDate,
            endDate,
        ],
        queryFn: () =>
            getRecentActivity(
                accountId!,
                limit,
                offset,
                minUsdValue,
                transactionType,
                tokenSymbol,
                tokenSymbolNot,
                txHash,
                fromAccount,
                fromAccountNot,
                toAccount,
                toAccountNot,
                startDate,
                endDate,
            ),
        enabled: !!accountId,
        staleTime: 1000 * 5, // 5 seconds (activity changes frequently)
        retry: 3,
        retryDelay: (attempt) => Math.min(1000 * 2 ** attempt, 30_000),
    });
}

export function useRecentActivityRow(
    accountId: string | null | undefined,
    id: number,
) {
    return useQuery({
        queryKey: ["recentActivity", accountId, "row", id],
        queryFn: () => (accountId ? getRecentActivityRow(accountId, id) : null),
        enabled: !!accountId && Number.isSafeInteger(id),
    });
}

export function useConfidentialHistoryRefreshStatus(
    accountId: string | null | undefined,
    enabled: boolean = true,
) {
    return useQuery({
        queryKey: ["confidentialHistoryRefreshStatus", accountId],
        queryFn: () =>
            accountId
                ? getConfidentialHistoryRefreshStatus(accountId)
                : Promise.resolve(null),
        enabled: enabled && !!accountId,
        staleTime: 1000 * 5,
        refetchInterval: (query) => {
            const cooldownEndsAt = query.state.data?.cooldownEndsAt;
            if (!cooldownEndsAt) return false;

            const remaining = new Date(cooldownEndsAt).getTime() - Date.now();
            return remaining > 0 ? Math.min(remaining, 1000 * 5) : 1000;
        },
    });
}

export function useRefreshConfidentialHistory(
    accountId: string | null | undefined,
) {
    const queryClient = useQueryClient();

    return useMutation({
        mutationFn: async () => {
            if (!accountId) {
                throw new Error("Missing account");
            }
            return refreshConfidentialHistory(accountId);
        },
        onSuccess: async (status) => {
            if (accountId && status) {
                queryClient.setQueryData(
                    ["confidentialHistoryRefreshStatus", accountId],
                    status,
                );
            }

            await Promise.all([
                queryClient.invalidateQueries({
                    queryKey: ["recentActivity", accountId],
                }),
                queryClient.invalidateQueries({
                    queryKey: ["treasuryAssets", accountId],
                }),
                queryClient.invalidateQueries({
                    queryKey: ["balanceChart", accountId],
                }),
            ]);
        },
        onError: async () => {
            if (!accountId) {
                return;
            }

            await queryClient.refetchQueries({
                queryKey: ["confidentialHistoryRefreshStatus", accountId],
                type: "active",
            });
        },
    });
}

/**
 * Frontend-only "refresh" for public (non-confidential) treasuries.
 *
 * Public treasuries have no backend drain to trigger — refreshing just
 * invalidates and refetches the already-existing queries (recent activity,
 * assets, balance chart). To keep parity with the confidential button we apply
 * a dummy client-side cooldown so the control can't be hammered.
 */
const PUBLIC_HISTORY_REFRESH_COOLDOWN_MS = 10 * 1000;

export interface PublicHistoryRefresh {
    isRefreshing: boolean;
    canRefresh: boolean;
    lastUpdatedAt: string | null;
    refresh: () => void;
}

export function usePublicHistoryRefresh(
    accountId: string | null | undefined,
    enabled: boolean = true,
): PublicHistoryRefresh {
    const queryClient = useQueryClient();
    const [isRefreshing, setIsRefreshing] = useState(false);
    const [lastUpdatedAt, setLastUpdatedAt] = useState<string | null>(null);
    const [cooldownEndsAt, setCooldownEndsAt] = useState<number | null>(null);
    const [now, setNow] = useState<number>(() => Date.now());

    // Tick once a second while cooling down so `canRefresh` re-evaluates and the
    // button re-enables when the cooldown expires.
    useEffect(() => {
        if (cooldownEndsAt === null) {
            return;
        }

        const interval = setInterval(() => {
            const current = Date.now();
            setNow(current);
            if (current >= cooldownEndsAt) {
                setCooldownEndsAt(null);
            }
        }, 1000);

        return () => clearInterval(interval);
    }, [cooldownEndsAt]);

    const isCoolingDown = cooldownEndsAt !== null && now < cooldownEndsAt;

    const refresh = useCallback(() => {
        if (!enabled || !accountId || isRefreshing || isCoolingDown) {
            return;
        }

        setIsRefreshing(true);
        void Promise.all([
            queryClient.invalidateQueries({
                queryKey: ["recentActivity", accountId],
            }),
            queryClient.invalidateQueries({
                queryKey: ["treasuryAssets", accountId],
            }),
            queryClient.invalidateQueries({
                queryKey: ["balanceChart", accountId],
            }),
        ]).finally(() => {
            setIsRefreshing(false);
            setLastUpdatedAt(new Date().toISOString());
            setCooldownEndsAt(Date.now() + PUBLIC_HISTORY_REFRESH_COOLDOWN_MS);
        });
    }, [accountId, enabled, isRefreshing, isCoolingDown, queryClient]);

    return {
        isRefreshing,
        canRefresh: enabled && !!accountId && !isRefreshing && !isCoolingDown,
        lastUpdatedAt,
        refresh,
    };
}

export function useRecentActivitySenders(
    accountId: string | null | undefined,
    transactionType?: string,
) {
    return useQuery({
        queryKey: ["recentActivitySenders", accountId, transactionType],
        queryFn: () => getRecentActivitySenders(accountId!, transactionType),
        enabled: !!accountId,
        staleTime: 1000 * 30,
    });
}

export function useRecentActivityRecipients(
    accountId: string | null | undefined,
    transactionType?: string,
) {
    return useQuery({
        queryKey: ["recentActivityRecipients", accountId, transactionType],
        queryFn: () => getRecentActivityRecipients(accountId!, transactionType),
        enabled: !!accountId,
        staleTime: 1000 * 30,
    });
}

/**
 * Hook to fetch export history for an account
 * Only updates when explicitly refetched (after export)
 */
export function useExportHistory(accountId: string | null | undefined) {
    return useQuery({
        queryKey: ["exportHistory", accountId],
        queryFn: () => getExportHistory(accountId!),
        enabled: !!accountId,
        staleTime: Infinity,
    });
}
