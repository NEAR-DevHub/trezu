/**
 * The public pay page must show the treasury's own deposit address, never the
 * `id` from the link (#1984). Bridge catalog and deposit-address RPC are
 * mocked; everything else goes to the sandbox.
 */
import { expect, test } from "./fixtures/test-with-pages";
import { ensureTreasury } from "./helpers/create-treasury";
import { createAccount } from "./helpers/sandbox-rpc";

const DAO_ID = "paylink.sputnik-dao.near";
const ACCOUNT_ID = "paylink.near";
const FORGED_ADDRESS = "6ytPZQWY9b7w3n7NgPHj8TGsnkTgw8gHFhtzBv2x8fcU";
const TREASURY_SOLANA_ADDRESS = "9nEuwANh8ZC12njQp51dWBJ7isaJa4nYGJdxK39FBYsL";
const NEAR_USDC =
    "nep141:17208628f84f5d6ad33f0da3bbbeb27ffcb398eac501a31bd6ad2011e36133a1";
const SOLANA_USDC =
    "nep141:sol-5ce3bf3a31af18be40ba30f721101b4341690186.omft.near";

const MOCK_BRIDGE_TOKENS = {
    assets: [
        {
            id: "usdc",
            assetName: "USDC",
            name: "USD Coin",
            icon: "https://s2.coinmarketcap.com/static/img/coins/128x128/3408.png",
            networks: [
                {
                    id: NEAR_USDC,
                    name: "Near Protocol",
                    symbol: "USDC",
                    chainId: "near:mainnet",
                    decimals: 6,
                    minDepositAmount: "5000000",
                },
                {
                    id: SOLANA_USDC,
                    name: "Solana",
                    symbol: "USDC",
                    chainId: "sol:mainnet",
                    decimals: 6,
                    minDepositAmount: "5000000",
                },
            ],
        },
    ],
};

test("Pay link ignores a forged id and shows the treasury's own address", async ({
    page,
    context,
    depositPage,
}) => {
    test.setTimeout(120_000);

    try {
        await createAccount(ACCOUNT_ID, "near", 10);
    } catch {
        // May already exist
    }
    await ensureTreasury({
        name: "Pay Link Test",
        accountId: DAO_ID,
        governors: [ACCOUNT_ID],
        financiers: [ACCOUNT_ID],
        requestors: [ACCOUNT_ID],
    });

    await context.route("**/api/intents/deposit-tokens**", (route) =>
        route.fulfill({ json: MOCK_BRIDGE_TOKENS }),
    );
    await context.route("**/api/intents/deposit-address", (route) => {
        const body = route.request().postDataJSON() as { accountId: string };
        return route.fulfill({
            json: {
                address:
                    body.accountId === DAO_ID ? TREASURY_SOLANA_ADDRESS : null,
                memo: null,
                quoteDepositAddress: null,
            },
        });
    });

    const address = depositPage.receiveAddress();

    await page.goto(
        `/${DAO_ID}/pay/public?id=attacker.near&token=usdc&network=${NEAR_USDC}`,
    );
    await expect(address).toHaveText(DAO_ID, { timeout: 30_000 });

    await page.goto(
        `/${DAO_ID}/pay/public?id=${FORGED_ADDRESS}&token=usdc&network=${SOLANA_USDC}`,
    );
    await expect(address).toHaveText(TREASURY_SOLANA_ADDRESS, {
        timeout: 30_000,
    });
    await expect(page.getByText(FORGED_ADDRESS)).toHaveCount(0);
});
