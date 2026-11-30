//! CCTP V2 interfaces and message layouts (amendment 0008, F-005): the
//! function signatures, event layouts and the two byte layouts, written as
//! data. No chain calls are made here.
//!
//! **Where each layout comes from.** Checked on 30 Nov 2026 against the
//! `master` branch of `circlefin/evm-cctp-contracts` (`src/v2/TokenMessengerV2.sol`,
//! `MessageTransmitterV2.sol`, `BaseTokenMessenger.sol`, `BaseMessageTransmitter.sol`,
//! `TokenMinterV2.sol`, `src/TokenMinter.sol`, `src/messages/v2/MessageV2.sol`,
//! `BurnMessageV2.sol`): the function and event signatures, the `indexed`
//! flags, and the byte offsets. Items that are **not** from those sources are
//! marked where they appear (the ERC-20 events of USDC itself, in particular).
//! The deployed contracts are checked by the read-only fork test of T-005-11
//! (`cctp_fork_tests.rs`).

use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::sol;

sol! {
    /// The token. `Mint` and `Burn` are Circle's FiatToken events, not from
    /// the CCTP sources; their layouts and their place in the burn and mint
    /// receipts were checked on mainnet by the fork test (T-005-11). Nothing
    /// in evmhot depends on them.
    interface IErc20 {
        function approve(address spender, uint256 value) returns (bool);
        function allowance(address owner, address spender) view returns (uint256);
        function balanceOf(address account) view returns (uint256);
        function totalSupply() view returns (uint256);
        function transfer(address to, uint256 value) returns (bool);
        function transferFrom(address from, address to, uint256 value) returns (bool);
        event Transfer(address indexed from, address indexed to, uint256 value);
        event Approval(address indexed owner, address indexed spender, uint256 value);
        event Mint(address indexed minter, address indexed to, uint256 amount);
        event Burn(address indexed burner, uint256 amount);
    }

    /// `TokenMessengerV2` (and `BaseTokenMessenger`): from source.
    interface ITokenMessengerV2 {
        function depositForBurn(
            uint256 amount,
            uint32 destinationDomain,
            bytes32 mintRecipient,
            address burnToken,
            bytes32 destinationCaller,
            uint256 maxFee,
            uint32 minFinalityThreshold
        );
        function depositForBurnWithHook(
            uint256 amount,
            uint32 destinationDomain,
            bytes32 mintRecipient,
            address burnToken,
            bytes32 destinationCaller,
            uint256 maxFee,
            uint32 minFinalityThreshold,
            bytes hookData
        );
        function localMinter() view returns (address);
        function localMessageTransmitter() view returns (address);
        function messageBodyVersion() view returns (uint32);
        function remoteTokenMessengers(uint32 domain) view returns (bytes32);
        function minFee() view returns (uint256);
        function getMinFeeAmount(uint256 amount) view returns (uint256);

        event DepositForBurn(
            address indexed burnToken,
            uint256 amount,
            address indexed depositor,
            bytes32 mintRecipient,
            uint32 destinationDomain,
            bytes32 destinationTokenMessenger,
            bytes32 destinationCaller,
            uint256 maxFee,
            uint32 indexed minFinalityThreshold,
            bytes hookData
        );
        event MintAndWithdraw(
            address indexed mintRecipient,
            uint256 amount,
            address indexed mintToken,
            uint256 feeCollected
        );
    }

    /// `MessageTransmitterV2` (and `BaseMessageTransmitter`).
    interface IMessageTransmitterV2 {
        function receiveMessage(bytes message, bytes attestation) returns (bool success);
        function usedNonces(bytes32 nonce) view returns (uint256);
        function localDomain() view returns (uint32);
        function version() view returns (uint32);

        event MessageSent(bytes message);
        event MessageReceived(
            address indexed caller,
            uint32 sourceDomain,
            bytes32 indexed nonce,
            bytes32 sender,
            uint32 indexed finalityThresholdExecuted,
            bytes messageBody
        );
    }

    /// `TokenMinterV2` (the reads come from `TokenController`/`TokenMinter`).
    interface ITokenMinterV2 {
        function burnLimitsPerMessage(address token) view returns (uint256);
        function getLocalToken(uint32 remoteDomain, bytes32 remoteToken) view returns (address);
    }
}

/// `MessageV2`'s version for V2 messages. The contract takes `version` as a
/// constructor argument; the Base deployment's messages carry 1 (fork test,
/// T-005-11).
pub const MESSAGE_VERSION: u32 = 1;
/// `messageBodyVersion` of the burn message (a constructor argument); the Base
/// deployment's burn bodies carry 1 (fork test, T-005-11).
pub const BURN_BODY_VERSION: u32 = 1;
/// `FinalityThresholds.sol`.
pub const FINALITY_THRESHOLD_FINALIZED: u32 = 2000;
pub const FINALITY_THRESHOLD_CONFIRMED: u32 = 1000;
pub const TOKEN_MESSENGER_MIN_FINALITY_THRESHOLD: u32 = 500;
/// `BaseTokenMessenger.MIN_FEE_MULTIPLIER`.
pub const MIN_FEE_MULTIPLIER: u64 = 10_000_000;

/// Length of `MessageV2`'s header (`MESSAGE_BODY_INDEX`).
pub const MESSAGE_HEADER_LEN: usize = 148;
/// Length of `BurnMessageV2` before the hook data (`HOOK_DATA_INDEX`).
pub const BURN_BODY_FIXED_LEN: usize = 228;

pub fn address_to_bytes32(a: Address) -> B256 {
    let mut out = [0u8; 32];
    out[12..].copy_from_slice(a.as_slice());
    B256::from(out)
}

pub fn bytes32_to_address(b: B256) -> Address {
    Address::from_slice(&b[12..])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}

fn b32_at(b: &[u8], i: usize) -> B256 {
    B256::from_slice(&b[i..i + 32])
}

/// `MessageV2`: `version u32 @0, sourceDomain u32 @4, destinationDomain u32 @8,
/// nonce bytes32 @12, sender bytes32 @44, recipient bytes32 @76,
/// destinationCaller bytes32 @108, minFinalityThreshold u32 @140,
/// finalityThresholdExecuted u32 @144, messageBody @148`. `abi.encodePacked`.
/// On the source chain the nonce and `finalityThresholdExecuted` are zero:
/// the attester fills them in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageV2 {
    pub version: u32,
    pub source_domain: u32,
    pub destination_domain: u32,
    pub nonce: B256,
    pub sender: B256,
    pub recipient: B256,
    pub destination_caller: B256,
    pub min_finality_threshold: u32,
    pub finality_threshold_executed: u32,
    pub body: Bytes,
}

impl MessageV2 {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(MESSAGE_HEADER_LEN + self.body.len());
        o.extend_from_slice(&self.version.to_be_bytes());
        o.extend_from_slice(&self.source_domain.to_be_bytes());
        o.extend_from_slice(&self.destination_domain.to_be_bytes());
        o.extend_from_slice(self.nonce.as_slice());
        o.extend_from_slice(self.sender.as_slice());
        o.extend_from_slice(self.recipient.as_slice());
        o.extend_from_slice(self.destination_caller.as_slice());
        o.extend_from_slice(&self.min_finality_threshold.to_be_bytes());
        o.extend_from_slice(&self.finality_threshold_executed.to_be_bytes());
        o.extend_from_slice(&self.body);
        o
    }

    pub fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() < MESSAGE_HEADER_LEN {
            return Err("Invalid message: too short".into());
        }
        Ok(Self {
            version: u32_at(b, 0),
            source_domain: u32_at(b, 4),
            destination_domain: u32_at(b, 8),
            nonce: b32_at(b, 12),
            sender: b32_at(b, 44),
            recipient: b32_at(b, 76),
            destination_caller: b32_at(b, 108),
            min_finality_threshold: u32_at(b, 140),
            finality_threshold_executed: u32_at(b, 144),
            body: Bytes::copy_from_slice(&b[MESSAGE_HEADER_LEN..]),
        })
    }
}

/// `BurnMessageV2`: `version u32 @0, burnToken bytes32 @4, mintRecipient
/// bytes32 @36, amount u256 @68, messageSender bytes32 @100, maxFee u256 @132,
/// feeExecuted u256 @164, expirationBlock u256 @196, hookData @228`. On the
/// source chain `feeExecuted` and `expirationBlock` are zero: the attester
/// fills them in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BurnMessageV2 {
    pub version: u32,
    pub burn_token: B256,
    pub mint_recipient: B256,
    pub amount: U256,
    pub message_sender: B256,
    pub max_fee: U256,
    pub fee_executed: U256,
    pub expiration_block: U256,
    pub hook_data: Bytes,
}

impl BurnMessageV2 {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(BURN_BODY_FIXED_LEN + self.hook_data.len());
        o.extend_from_slice(&self.version.to_be_bytes());
        o.extend_from_slice(self.burn_token.as_slice());
        o.extend_from_slice(self.mint_recipient.as_slice());
        o.extend_from_slice(&self.amount.to_be_bytes::<32>());
        o.extend_from_slice(self.message_sender.as_slice());
        o.extend_from_slice(&self.max_fee.to_be_bytes::<32>());
        o.extend_from_slice(&self.fee_executed.to_be_bytes::<32>());
        o.extend_from_slice(&self.expiration_block.to_be_bytes::<32>());
        o.extend_from_slice(&self.hook_data);
        o
    }

    pub fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() < BURN_BODY_FIXED_LEN {
            return Err("Invalid burn message: too short".into());
        }
        let u = |i: usize| U256::from_be_slice(&b[i..i + 32]);
        Ok(Self {
            version: u32_at(b, 0),
            burn_token: b32_at(b, 4),
            mint_recipient: b32_at(b, 36),
            amount: u(68),
            message_sender: b32_at(b, 100),
            max_fee: u(132),
            fee_executed: u(164),
            expiration_block: u(196),
            hook_data: Bytes::copy_from_slice(&b[BURN_BODY_FIXED_LEN..]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::sol_types::{SolCall, SolEvent};

    #[test]
    fn req_sw_16_selectors_and_topics_follow_the_v2_signatures() {
        // The canonical signatures, written out, hashed independently of `sol!`.
        let sel = |s: &str| alloy::primitives::keccak256(s.as_bytes())[..4].to_vec();
        assert_eq!(
            ITokenMessengerV2::depositForBurnCall::SELECTOR.to_vec(),
            sel("depositForBurn(uint256,uint32,bytes32,address,bytes32,uint256,uint32)")
        );
        assert_eq!(
            IMessageTransmitterV2::receiveMessageCall::SELECTOR.to_vec(),
            sel("receiveMessage(bytes,bytes)")
        );
        assert_eq!(
            IMessageTransmitterV2::usedNoncesCall::SELECTOR.to_vec(),
            sel("usedNonces(bytes32)")
        );
        assert_eq!(
            ITokenMinterV2::burnLimitsPerMessageCall::SELECTOR.to_vec(),
            sel("burnLimitsPerMessage(address)")
        );
        assert_eq!(
            ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH,
            alloy::primitives::keccak256(
                b"DepositForBurn(address,uint256,address,bytes32,uint32,bytes32,bytes32,uint256,uint32,bytes)"
            )
        );
        assert_eq!(
            IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH,
            alloy::primitives::keccak256(
                b"MessageReceived(address,uint32,bytes32,bytes32,uint32,bytes)"
            )
        );
        assert_eq!(
            IMessageTransmitterV2::MessageSent::SIGNATURE_HASH,
            alloy::primitives::keccak256(b"MessageSent(bytes)")
        );
        assert_eq!(
            IErc20::Transfer::SIGNATURE_HASH.to_string(),
            "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
        );
    }

    #[test]
    fn req_sw_16_message_layouts_sit_at_circles_offsets() {
        let m = MessageV2 {
            version: 1,
            source_domain: 6,
            destination_domain: 7,
            nonce: B256::repeat_byte(0x11),
            sender: B256::repeat_byte(0x22),
            recipient: B256::repeat_byte(0x33),
            destination_caller: B256::repeat_byte(0x44),
            min_finality_threshold: 2000,
            finality_threshold_executed: 2000,
            body: Bytes::from_static(&[0xaa, 0xbb]),
        };
        let b = m.encode();
        assert_eq!(b.len(), 150);
        assert_eq!(b[3], 1);
        assert_eq!(b[7], 6);
        assert_eq!(b[11], 7);
        assert_eq!(&b[12..44], &[0x11; 32]);
        assert_eq!(&b[44..76], &[0x22; 32]);
        assert_eq!(&b[76..108], &[0x33; 32]);
        assert_eq!(&b[108..140], &[0x44; 32]);
        assert_eq!(u32::from_be_bytes(b[140..144].try_into().unwrap()), 2000);
        assert_eq!(u32::from_be_bytes(b[144..148].try_into().unwrap()), 2000);
        assert_eq!(&b[148..], &[0xaa, 0xbb]);
        assert_eq!(MessageV2::decode(&b).unwrap(), m);

        let burn = BurnMessageV2 {
            version: 1,
            burn_token: B256::repeat_byte(0x55),
            mint_recipient: B256::repeat_byte(0x66),
            amount: U256::from(1_000_000u64),
            message_sender: B256::repeat_byte(0x77),
            max_fee: U256::from(5u8),
            fee_executed: U256::from(2u8),
            expiration_block: U256::from(999u64),
            hook_data: Bytes::from_static(&[0x01]),
        };
        let b = burn.encode();
        assert_eq!(b.len(), 229);
        assert_eq!(&b[4..36], &[0x55; 32]);
        assert_eq!(&b[36..68], &[0x66; 32]);
        assert_eq!(U256::from_be_slice(&b[68..100]), U256::from(1_000_000u64));
        assert_eq!(&b[100..132], &[0x77; 32]);
        assert_eq!(U256::from_be_slice(&b[132..164]), U256::from(5u8));
        assert_eq!(U256::from_be_slice(&b[164..196]), U256::from(2u8));
        assert_eq!(U256::from_be_slice(&b[196..228]), U256::from(999u64));
        assert_eq!(b[228], 1);
        assert_eq!(BurnMessageV2::decode(&b).unwrap(), burn);
        assert!(MessageV2::decode(&[0u8; 147]).is_err());
        assert!(BurnMessageV2::decode(&[0u8; 227]).is_err());
    }
}
