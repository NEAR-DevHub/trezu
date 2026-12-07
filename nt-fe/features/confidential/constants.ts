export const V1_SIGNER_CONTRACT = "v1.signer";
export const V1_SIGNER_GAS = "15000000000000"; // 15 TGas for MPC signing

/** EdDSA domain for treasuries created before the MPC key rotation. */
export const MPC_EDDSA_DOMAIN_LEGACY = 1;
/** EdDSA domain for treasuries created after the MPC key rotation. */
export const MPC_EDDSA_DOMAIN_CURRENT = 5;
