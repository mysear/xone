use num_bigint::BigUint;
use num_traits::ToPrimitive;

pub(super) struct GridQuotes<T> {
    amounts: Vec<BigUint>,
    floor_ids: Vec<usize>,
    residues: Vec<usize>,
    // None means unpriced. Some(None) caches a failed price.
    slots: Vec<Option<Option<T>>>,
    #[cfg(test)]
    reference: std::collections::BTreeMap<(usize, BigUint), Option<Option<T>>>,
    #[cfg(test)]
    boundaries: Vec<BigUint>,
}

impl<T> GridQuotes<T> {
    pub(super) fn new(boundaries: &[BigUint], routes: usize) -> Self {
        let parts = boundaries.len() - 1;
        let remainder = (&boundaries[parts] % parts).to_usize().unwrap();
        let mut amounts = Vec::with_capacity(2 * parts);
        let mut floor_ids = Vec::with_capacity(parts + 1);
        let mut residues = Vec::with_capacity(parts + 1);
        for (part, floor) in boundaries.iter().enumerate() {
            // The next floor can coincide with the previous ceiling.
            if amounts.last() != Some(floor) {
                amounts.push(floor.clone());
            }
            floor_ids.push(amounts.len() - 1);
            let residue = part * remainder % parts;
            residues.push(residue);
            if residue != 0 {
                amounts.push(floor + 1u8);
            }
        }
        let slots = std::iter::repeat_with(|| None).take(routes * amounts.len()).collect();
        Self {
            amounts,
            floor_ids,
            residues,
            slots,
            #[cfg(test)]
            reference: Default::default(),
            #[cfg(test)]
            boundaries: boundaries.to_vec(),
        }
    }

    pub(super) fn slot(
        &mut self,
        route: usize,
        used: usize,
        end: usize,
    ) -> (&BigUint, &mut Option<Option<T>>) {
        // Subtracting two floored boundaries rounds the span up exactly on a residue wrap.
        let carry = usize::from(self.residues[end] < self.residues[used]);
        let id = self.floor_ids[end - used] + carry;
        #[cfg(test)]
        if crate::reference_enabled() {
            let amount = &self.boundaries[end] - &self.boundaries[used];
            assert_eq!(amount, self.amounts[id]);
            return (&self.amounts[id], self.reference.entry((route, amount)).or_default());
        }
        (&self.amounts[id], &mut self.slots[route * self.amounts.len() + id])
    }
}

#[test]
fn every_grid_span_reuses_the_slot_for_its_exact_amount() {
    for parts in 1..=crate::MAX_INDEPENDENT_GRID_PARTS {
        for remainder in 0..parts {
            for unit in [BigUint::from(1u8), BigUint::from(1u8) << 250usize] {
                let total = unit * parts + remainder;
                let boundaries = (0..=parts)
                    .map(|part| &total * part / parts)
                    .collect::<Vec<_>>();
                let mut quotes = GridQuotes::<usize>::new(&boundaries, 2);
                let mut reference = std::collections::BTreeMap::new();
                for used in 0..parts {
                    for end in used + 1..=parts {
                        let amount = &boundaries[end] - &boundaries[used];
                        let (actual, slot) = quotes.slot(0, used, end);
                        assert_eq!(*actual, amount);
                        let rank = used * parts + end;
                        assert_eq!(slot.replace(Some(rank)).flatten(), reference.insert(amount, rank));
                        assert!(quotes.slot(1, used, end).1.is_none());
                    }
                }
            }
        }
    }
}
