use xone_domain::spl_token_2022::{TransferFee, TransferFeeAccount};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

fn valid_account(withheld: u64, immutable: bool, reverse: bool) -> Vec<u8> {
    let mut data = vec![0; 166];
    data[165] = 2;
    let fee = [2, 0, 8, 0, withheld.to_le_bytes()[0], withheld.to_le_bytes()[1], withheld.to_le_bytes()[2], withheld.to_le_bytes()[3], withheld.to_le_bytes()[4], withheld.to_le_bytes()[5], withheld.to_le_bytes()[6], withheld.to_le_bytes()[7]];
    let immutable_ext = [7, 0, 0, 0];
    if reverse && immutable {
        data.extend_from_slice(&immutable_ext);
        data.extend_from_slice(&fee);
    } else {
        data.extend_from_slice(&fee);
        if immutable {
            data.extend_from_slice(&immutable_ext);
        }
    }
    data
}

fn independent_parse(data: &[u8]) -> Option<(u64, bool)> {
    if !matches!(data.len(), 178 | 182) || data[165] != 2 {
        return None;
    }
    let mut pos = 166;
    let mut withheld = None;
    let mut immutable = false;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return None;
        }
        let kind = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let size = usize::from(u16::from_le_bytes([data[pos + 2], data[pos + 3]]));
        pos += 4;
        if pos + size > data.len() {
            return None;
        }
        match (kind, size) {
            (2, 8) if withheld.is_none() => {
                withheld = Some(u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()));
            }
            (7, 0) if !immutable => immutable = true,
            _ => return None,
        }
        pos += size;
    }
    withheld.map(|value| (value, immutable))
}

#[test]
fn token2022_tlv_valid_sequences_match_independent_parser() {
    let mut rng = Rng(0x74b1_0fd2_9113_6a01);
    let mut accepted = 0;
    for i in 0..500 {
        let withheld = rng.next();
        let immutable = i % 2 == 0;
        let bytes = valid_account(withheld, immutable, i % 3 == 0);
        let expected = independent_parse(&bytes).unwrap();
        let actual = TransferFeeAccount::unpack(&bytes).unwrap();
        assert_eq!((actual.withheld, actual.immutable_owner), expected);
        accepted += 1;
    }
    println!("token2022 valid_tlv samples=500 accepted={accepted}");
    assert_eq!(accepted, 500);
}

#[test]
fn token2022_tlv_single_faults_are_rejected() {
    let mut rejected = 0;
    for i in 0..1000 {
        let mut bytes = valid_account(i as u64, false, false);
        match i % 11 {
            0 => bytes[168..170].copy_from_slice(&0u16.to_le_bytes()),
            1 => bytes[168..170].copy_from_slice(&1u16.to_le_bytes()),
            2 => bytes[168..170].copy_from_slice(&u16::MAX.to_le_bytes()),
            3 => bytes[166..168].copy_from_slice(&7u16.to_le_bytes()),
            4 => bytes[166..168].copy_from_slice(&9u16.to_le_bytes()),
            5 => bytes[166..168].copy_from_slice(&7u16.to_le_bytes()),
            6 => bytes.truncate(177),
            7 => bytes.push(0),
            8 => bytes[165] = 1,
            9 => bytes[166..170].copy_from_slice(&[2, 0, 9, 0]),
            _ => bytes.extend_from_slice(&[2, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        }
        let expected = independent_parse(&bytes);
        let actual = TransferFeeAccount::unpack(&bytes);
        assert_eq!(actual.as_ref().ok().map(|v| (v.withheld, v.immutable_owner)), expected, "TLV case {i}");
        if actual.is_err() {
            rejected += 1;
        }
    }
    println!("token2022 single_fault samples=1000 rejected={rejected}");
    assert_eq!(rejected, 1000);
}

fn independent_fee(gross: u64, bps: u16, cap: u64) -> u64 {
    let raw = (u128::from(gross) * u128::from(bps)).div_ceil(10_000);
    raw.min(u128::from(cap)) as u64
}

fn independent_gross(net: u64, bps: u16, cap: u64) -> Option<u64> {
    if net == 0 {
        return Some(0);
    }
    let fee = if bps == 10_000 {
        u128::from(cap)
    } else {
        (u128::from(net) * u128::from(bps))
            .div_ceil(u128::from(10_000 - bps))
            .min(u128::from(cap))
    };
    let gross = u128::from(net) + fee;
    if gross > u128::from(u64::MAX) {
        return None;
    }
    let gross = gross as u64;
    (gross - independent_fee(gross, bps, cap) == net).then_some(gross)
}

#[test]
fn token2022_fee_and_gross_match_independent_ceil_formula() {
    let mut rng = Rng(0x11d5_6e90_9a4c_71f2);
    let mut checked = 0;
    for i in 0..2000 {
        let bps = match i % 5 {
            0 => 0,
            1 => 1,
            2 => 9_999,
            3 => 10_000,
            _ => (rng.next() % 10_001) as u16,
        };
        let cap = match i % 4 {
            0 => 0,
            1 => 1,
            2 => u64::MAX,
            _ => rng.next(),
        };
        let net = match i % 5 {
            0 => 0,
            1 => 1,
            2 => u64::MAX,
            _ => rng.next(),
        };
        let mut mint = vec![0u8; 278];
        mint[45] = 1;
        mint[165..170].copy_from_slice(&[1, 1, 0, 108, 0]);
        mint[242..250].copy_from_slice(&0u64.to_le_bytes());
        mint[260..268].copy_from_slice(&0u64.to_le_bytes());
        mint[250..258].copy_from_slice(&cap.to_le_bytes());
        mint[258..260].copy_from_slice(&bps.to_le_bytes());
        mint[268..276].copy_from_slice(&cap.to_le_bytes());
        mint[276..278].copy_from_slice(&bps.to_le_bytes());
        let fee = TransferFee::from_mint(&mint, 0).unwrap();
        assert_eq!(fee.fee(net), independent_fee(net, bps, cap));
        assert_eq!(fee.gross(net).ok(), independent_gross(net, bps, cap));
        checked += 1;
    }
    println!("token2022 fee_formula samples=2000 checked={checked}");
    assert_eq!(checked, 2000);
}
