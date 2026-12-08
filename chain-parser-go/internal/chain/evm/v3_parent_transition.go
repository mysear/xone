package evm

import (
	"errors"
	"math/big"
	"sort"
	"strconv"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

type v3ParentTransition struct {
	before, after        *domain.V3State
	price                domain.Amount
	tick                 int32
	liquidity            *big.Int
	positions            map[int32]*domain.V3TickLiquidity
	checkOracle          bool
	oracleHeadMayChange  bool
	oracleTicksMayChange bool
}

// VerifyNativePoolTransitions checks observations linked by a complete native
// receipt window. The caller supplies the snapshot immediately before it.
func VerifyNativePoolTransitions(chain config.Chain, parent, child []domain.Pool, blocks []domain.FactBlock) error {
	if chain.BlockIntegrity != ChainNativeCommitmentsV2 || len(parent) == 0 || len(blocks) == 0 {
		return nil
	}
	decoder := SwapJournalDecoder(chain, child)
	if chain.Key == "evm:43114" {
		decoder = AvalancheSettlementSwapDecoder(chain)
	} else {
		if err := verifyNativeV2Window(chain, parent, child, blocks); err != nil {
			return err
		}
	}
	decoder, _ = domain.SplitTridentSwapDecoder(decoder)
	if err := verifyNativeV3ParentTransitions(decoder, parent, child, blocks); err != nil {
		return err
	}
	return verifyNativePancakeV3FeeReceipts(parent, child, blocks)
}

func verifyNativeV3ParentTransitions(decoder string, parent, child []domain.Pool, blocks []domain.FactBlock) error {
	before := make(map[string]*domain.V3State)
	for _, pool := range parent {
		if domain.NativeV3JournalPool(decoder, pool) {
			before[pool.PoolID] = pool.ConcentratedCore()
		}
	}
	if len(before) == 0 {
		return nil
	}
	states := make(map[string]*v3ParentTransition)
	for _, pool := range child {
		parent := before[pool.PoolID]
		if parent == nil || !domain.NativeV3JournalPool(decoder, pool) {
			continue
		}
		core := pool.ConcentratedCore()
		if core == nil || parent.TickSpacing != core.TickSpacing {
			return errors.New("V3_PARENT_TICK_SPACING_MISMATCH")
		}
		liquidity := parent.Liquidity.Big()
		if liquidity == nil {
			return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
		}
		states[pool.PoolID] = &v3ParentTransition{
			before: parent, after: core, price: parent.SqrtPriceX96, tick: parent.Tick, liquidity: liquidity,
			checkOracle: pool.Protocol == "uniswap-v3" || pool.Protocol == "pancake-v3",
		}
	}
	if len(states) == 0 {
		return nil
	}
	for _, block := range blocks {
		lastSwap := make(map[string]uint64)
		for _, swap := range block.Swaps {
			state := states[swap.PoolID]
			if state == nil {
				continue
			}
			end := swap.Concentrated
			if end == nil {
				return errors.New("V3_NATIVE_SWAP_STATE_REQUIRED")
			}
			liquidity := end.Liquidity.Big()
			if liquidity == nil {
				return errors.New("V3_NATIVE_SWAP_STATE_REQUIRED")
			}
			if end.Tick != state.tick {
				state.oracleHeadMayChange = true
				state.oracleTicksMayChange = true
			}
			state.price, state.tick, state.liquidity = end.SqrtPriceX96, end.Tick, liquidity
			lastSwap[swap.PoolID] = swap.LogIndex
		}
		for _, event := range block.Liquidity {
			state := states[event.PoolID]
			if state == nil {
				continue
			}
			if event.Initialization != nil {
				return errors.New("FACT_CL_INITIALIZATION_ORDER")
			}
			if event.Concentrated == nil {
				// A retained position event without its original range or delta
				// cannot establish that this pool's oracle was untouched.
				if event.Kind == "MINT" || event.Kind == "BURN" {
					state.oracleHeadMayChange = true
					state.oracleTicksMayChange = true
				}
				continue
			}
			last, swapped := lastSwap[event.PoolID]
			if err := state.applyPosition(event, !swapped || event.LogIndex > last); err != nil {
				return err
			}
		}
	}
	for _, pool := range child {
		if state := states[pool.PoolID]; state != nil {
			if err := state.verify(); err != nil {
				return err
			}
		}
	}
	return verifyNativeV3OracleTransitions(states, blocks)
}

func (s *v3ParentTransition) applyPosition(event domain.LiquidityFact, afterLastSwap bool) error {
	change := event.Concentrated
	delta := change.Liquidity.Big()
	if delta == nil || delta.Sign() < 0 {
		return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
	}
	if delta.Sign() == 0 {
		return nil
	}
	if event.Kind == "BURN" {
		delta.Neg(delta)
	}
	for side, tick := range [2]int32{change.TickLower, change.TickUpper} {
		value := s.positions[tick]
		if value == nil {
			if !s.before.CoversPositionTick(tick) || !s.after.CoversPositionTick(tick) {
				continue
			}
			var err error
			value, err = s.before.PositionTickLiquidity(tick)
			if err != nil {
				return err
			}
			if s.positions == nil {
				s.positions = make(map[int32]*domain.V3TickLiquidity)
			}
			s.positions[tick] = value
		}
		if !value.Apply(delta, side == 1) {
			return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
		}
	}
	inRange := change.TickLower <= s.tick && s.tick < change.TickUpper
	// If any swap changed tick, the head is already marked as writable.
	// Otherwise this tick is valid for every position event in the block.
	s.oracleHeadMayChange = s.oracleHeadMayChange || inRange
	if afterLastSwap && inRange {
		s.liquidity.Add(s.liquidity, delta)
		if s.liquidity.Sign() < 0 || s.liquidity.BitLen() > 128 {
			return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
		}
	}
	return nil
}

func (s *v3ParentTransition) verifyOracle() error {
	before, after := s.before.Oracle, s.after.Oracle
	if !s.checkOracle || before == nil || after == nil {
		return nil
	}
	// The permissionless growth call can raise the target cardinality even
	// when no swap or position update took place in this window.
	if after.ObservationCardinalityNext < before.ObservationCardinalityNext {
		return errors.New("V3_PARENT_ORACLE_CARDINALITY_NEXT_MISMATCH")
	}
	if !s.oracleHeadMayChange && (before.ObservationIndex != after.ObservationIndex ||
		before.ObservationCardinality != after.ObservationCardinality || before.LatestObservation != after.LatestObservation) {
		return errors.New("V3_PARENT_ORACLE_HEAD_MISMATCH")
	}
	if s.oracleTicksMayChange {
		return nil
	}
	left, right := before.Ticks, after.Ticks
	for len(left) > 0 && len(right) > 0 {
		switch {
		case left[0].Tick < right[0].Tick:
			left = left[1:]
		case right[0].Tick < left[0].Tick:
			right = right[1:]
		default:
			if s.positions[left[0].Tick] == nil && left[0] != right[0] {
				return errors.New("V3_PARENT_ORACLE_TICK_MISMATCH")
			}
			left, right = left[1:], right[1:]
		}
	}
	return nil
}

func (s *v3ParentTransition) verify() error {
	if s.after.Tick != s.tick || s.after.SqrtPriceX96 != s.price {
		return errors.New("V3_PARENT_PRICE_MISMATCH")
	}
	if s.after.Liquidity.String() != s.liquidity.String() {
		return errors.New("V3_PARENT_LIQUIDITY_MISMATCH")
	}
	for tick, value := range s.positions {
		matches, err := value.Matches(s.after, tick)
		if err != nil {
			return err
		}
		if !matches {
			return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
		}
	}
	// A swap moves the bitmap window, but changes no tick's gross or net.
	// Compare unchanged rows only where both snapshots prove the word.
	left, right := s.before.Ticks, s.after.Ticks
	for len(left) > 0 || len(right) > 0 {
		switch {
		case len(right) == 0 || len(left) > 0 && left[0].Tick < right[0].Tick:
			tick := left[0].Tick
			if s.positions[tick] == nil && s.after.CoversPositionTick(tick) {
				return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
			}
			left = left[1:]
		case len(left) == 0 || right[0].Tick < left[0].Tick:
			tick := right[0].Tick
			if s.positions[tick] == nil && s.before.CoversPositionTick(tick) {
				return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
			}
			right = right[1:]
		default:
			if s.positions[left[0].Tick] == nil && left[0] != right[0] {
				return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
			}
			left, right = left[1:], right[1:]
		}
	}
	return s.verifyOracle()
}

type v3OracleReplayTick struct {
	value, expected domain.V3TickOracle
	position        *domain.V3TickLiquidity
	cleared         bool
}

type v3OracleReplay struct {
	before                     *domain.V3State
	after                      *domain.V3OracleState
	tick                       int32
	liquidity                  *big.Int
	latest                     domain.V3OracleObservation
	index, cardinality, target uint32
	fullGrowth                 bool
	wrote                      bool
	ticks                      []v3OracleReplayTick
}

func verifyNativeV3OracleTransitions(states map[string]*v3ParentTransition, blocks []domain.FactBlock) error {
	replays := make(map[string]*v3OracleReplay)
	for pool, state := range states {
		before, after := state.before.Oracle, state.after.Oracle
		if !state.checkOracle || before == nil || after == nil || before.BankUnixTimestamp == 0 || after.BankUnixTimestamp == 0 {
			continue
		}
		replays[pool] = &v3OracleReplay{
			before: state.before, after: after, tick: state.before.Tick, liquidity: state.before.Liquidity.Big(),
			latest: before.LatestObservation, index: before.ObservationIndex, cardinality: before.ObservationCardinality,
			target: before.ObservationCardinalityNext, fullGrowth: true,
		}
	}
	if len(replays) == 0 {
		return nil
	}
	// Older facts may omit the clock or the original position delta.
	// The existing quiet transition checks cover those records.
	for _, block := range blocks {
		if block.Block.TimestampMS == 0 {
			return nil
		}
		for _, event := range block.Liquidity {
			if (event.Kind == "MINT" || event.Kind == "BURN") && event.Concentrated == nil {
				delete(replays, event.PoolID)
			}
		}
		for pool, replay := range replays {
			if block.NativeV3 == nil || !block.NativeV3.Pools[pool].Oracle {
				replay.fullGrowth = false
			}
		}
	}
	if len(replays) == 0 {
		return nil
	}
	for _, replay := range replays {
		if replay.before.Oracle.BankUnixTimestamp > blocks[0].Block.TimestampMS/1000 || replay.after.BankUnixTimestamp != blocks[len(blocks)-1].Block.TimestampMS/1000 {
			return errors.New("V3_PARENT_ORACLE_CLOCK_MISMATCH")
		}
		if replay.cardinality == 0 || replay.index >= replay.cardinality {
			return errors.New("V3_PARENT_ORACLE_HEAD_MISMATCH")
		}
		replay.bindCommonTicks()
	}
	for i, block := range blocks {
		stamp := block.Block.TimestampMS
		if stamp%1000 != 0 || (i > 0 && stamp < blocks[i-1].Block.TimestampMS) {
			return errors.New("V3_PARENT_ORACLE_CLOCK_MISMATCH")
		}
		if err := replayV3OracleBlock(replays, block, uint32(stamp/1000)); err != nil {
			return err
		}
	}
	for _, replay := range replays {
		if err := replay.verify(); err != nil {
			return err
		}
	}
	return nil
}

func replayV3OracleBlock(replays map[string]*v3OracleReplay, block domain.FactBlock, timestamp uint32) error {
	swaps, positions := block.Swaps, block.Liquidity
	var grows []domain.NativeV3ReceiptEvent
	if block.NativeV3 != nil {
		grows = block.NativeV3.Events
	}
	lastLog := make(map[string]uint64)
	for len(swaps) > 0 || len(positions) > 0 || len(grows) > 0 {
		if len(grows) > 0 && grows[0].Kind != "grow" {
			grows = grows[1:]
			continue
		}
		var swap *domain.SwapFact
		var position *domain.LiquidityFact
		var grow *domain.NativeV3ReceiptEvent
		var pool string
		var index uint64
		switch {
		case len(grows) > 0 && (len(swaps) == 0 || grows[0].LogIndex <= swaps[0].LogIndex) &&
			(len(positions) == 0 || grows[0].LogIndex <= positions[0].LogIndex):
			grow = &grows[0]
			pool, index = grow.PoolID, grow.LogIndex
			grows = grows[1:]
		case len(positions) == 0 || len(swaps) > 0 && swaps[0].LogIndex <= positions[0].LogIndex:
			swap = &swaps[0]
			pool, index = swap.PoolID, swap.LogIndex
			swaps = swaps[1:]
		default:
			position = &positions[0]
			pool, index = position.PoolID, position.LogIndex
			positions = positions[1:]
		}
		replay := replays[pool]
		if replay == nil || (grow != nil && !replay.fullGrowth) {
			continue
		}
		if last, seen := lastLog[pool]; seen && index <= last {
			return errors.New("V3_PARENT_ORACLE_EVENT_ORDER")
		}
		lastLog[pool] = index
		switch {
		case grow != nil:
			if grow.OldSetting != replay.target || grow.NewSetting <= replay.target || grow.NewSetting > 65535 {
				return errors.New("V3_PARENT_ORACLE_CARDINALITY_NEXT_MISMATCH")
			}
			replay.target = grow.NewSetting
		case swap != nil:
			if err := replay.applySwap(swap.Concentrated, timestamp); err != nil {
				return err
			}
		case position.Concentrated != nil:
			if err := replay.applyPosition(*position, timestamp); err != nil {
				return err
			}
		}
	}
	return nil
}

func (r *v3OracleReplay) bindCommonTicks() {
	left, right := r.before.Oracle.Ticks, r.after.Ticks
	for len(left) > 0 && len(right) > 0 {
		switch {
		case left[0].Tick < right[0].Tick:
			left = left[1:]
		case right[0].Tick < left[0].Tick:
			right = right[1:]
		default:
			r.ticks = append(r.ticks, v3OracleReplayTick{value: left[0], expected: right[0]})
			left, right = left[1:], right[1:]
		}
	}
}

func (r *v3OracleReplay) applySwap(end *domain.ConcentratedSwapState, timestamp uint32) error {
	if end.Tick != r.tick {
		observation, err := r.observe(timestamp)
		if err != nil {
			return err
		}
		// Both directions cross precisely the initialized ticks in (lower, upper].
		lower, upper := min(r.tick, end.Tick), max(r.tick, end.Tick)
		first := sort.Search(len(r.ticks), func(i int) bool { return r.ticks[i].value.Tick > lower })
		for i := first; i < len(r.ticks) && r.ticks[i].value.Tick <= upper; i++ {
			entry := &r.ticks[i]
			if !entry.cleared {
				if err := crossV3OracleTick(&entry.value, observation); err != nil {
					return err
				}
			}
		}
		r.write(observation)
	}
	r.tick, r.liquidity = end.Tick, end.Liquidity.Big()
	return nil
}

func (r *v3OracleReplay) applyPosition(event domain.LiquidityFact, timestamp uint32) error {
	change := event.Concentrated
	delta := change.Liquidity.Big()
	if delta.Sign() == 0 {
		return nil
	}
	if event.Kind == "BURN" {
		delta.Neg(delta)
	}
	if change.TickLower <= r.tick && r.tick < change.TickUpper {
		observation, err := r.observe(timestamp)
		if err != nil {
			return err
		}
		r.write(observation)
		r.liquidity.Add(r.liquidity, delta)
		if r.liquidity.Sign() < 0 || r.liquidity.BitLen() > 128 {
			return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
		}
	}
	for side, tick := range [...]int32{change.TickLower, change.TickUpper} {
		i := sort.Search(len(r.ticks), func(i int) bool { return r.ticks[i].value.Tick >= tick })
		if i == len(r.ticks) || r.ticks[i].value.Tick != tick || r.ticks[i].cleared {
			continue
		}
		row := &r.ticks[i]
		if row.position == nil {
			position, err := r.before.PositionTickLiquidity(tick)
			if err != nil {
				return err
			}
			row.position = position
		}
		if !row.position.Apply(delta, side == 1) {
			return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
		}
		// A clear followed by reinitialization requires a new outside baseline.
		row.cleared = !row.position.Initialized()
	}
	return nil
}

var v3OracleSecondsModulus = new(big.Int).Lsh(big.NewInt(1), 160)

func (r *v3OracleReplay) observe(timestamp uint32) (domain.V3OracleObservation, error) {
	if timestamp == r.latest.BlockTimestamp {
		return r.latest, nil
	}
	cumulative, err := domain.ParseV3OracleCumulative(r.latest.TickCumulative)
	if err != nil {
		return domain.V3OracleObservation{}, err
	}
	delta := timestamp - r.latest.BlockTimestamp
	cumulative += int64(r.tick) * int64(delta)
	liquidity := r.liquidity
	if liquidity.Sign() == 0 {
		liquidity = big.NewInt(1)
	}
	seconds := new(big.Int).Lsh(new(big.Int).SetUint64(uint64(delta)), 128)
	seconds.Quo(seconds, liquidity)
	previous := r.latest.SecondsPerLiquidityCumulativeX128.Big()
	if previous == nil || previous.Sign() < 0 || previous.BitLen() > 160 {
		return domain.V3OracleObservation{}, errors.New("V3_ORACLE_SECONDS_PER_LIQUIDITY")
	}
	seconds.Add(seconds, previous).Mod(seconds, v3OracleSecondsModulus)
	return domain.V3OracleObservation{
		BlockTimestamp: timestamp, TickCumulative: strconv.FormatInt(cumulative<<8>>8, 10),
		SecondsPerLiquidityCumulativeX128: domain.Amount(seconds.String()),
	}, nil
}

func (r *v3OracleReplay) write(observation domain.V3OracleObservation) {
	if observation.BlockTimestamp == r.latest.BlockTimestamp {
		return
	}
	if r.target > r.cardinality && r.index == r.cardinality-1 {
		r.cardinality = r.target
	}
	r.index = (r.index + 1) % r.cardinality
	r.latest, r.wrote = observation, true
}

func crossV3OracleTick(row *domain.V3TickOracle, observation domain.V3OracleObservation) error {
	global, err := domain.ParseV3OracleCumulative(observation.TickCumulative)
	if err != nil {
		return err
	}
	outside, err := domain.ParseV3OracleCumulative(row.TickCumulativeOutside)
	if err != nil {
		return err
	}
	row.TickCumulativeOutside = strconv.FormatInt((global-outside)<<8>>8, 10)
	seconds := observation.SecondsPerLiquidityCumulativeX128.Big()
	previous := row.SecondsPerLiquidityOutsideX128.Big()
	if seconds == nil || previous == nil || previous.Sign() < 0 || previous.BitLen() > 160 {
		return errors.New("V3_ORACLE_SECONDS_PER_LIQUIDITY")
	}
	seconds.Sub(seconds, previous).Mod(seconds, v3OracleSecondsModulus)
	row.SecondsPerLiquidityOutsideX128 = domain.Amount(seconds.String())
	row.SecondsOutside = observation.BlockTimestamp - row.SecondsOutside
	return nil
}

func (r *v3OracleReplay) verify() error {
	if r.latest != r.after.LatestObservation {
		return errors.New("V3_PARENT_ORACLE_HEAD_MISMATCH")
	}
	if r.fullGrowth && r.target != r.after.ObservationCardinalityNext {
		return errors.New("V3_PARENT_ORACLE_CARDINALITY_NEXT_MISMATCH")
	}
	// In old windows without growth coverage, the ordering of increases can
	// affect index and cardinality. The observation values are still known.
	if (r.fullGrowth || r.target == r.after.ObservationCardinalityNext || !r.wrote) &&
		(r.index != r.after.ObservationIndex || r.cardinality != r.after.ObservationCardinality) {
		return errors.New("V3_PARENT_ORACLE_HEAD_MISMATCH")
	}
	for _, tick := range r.ticks {
		if !tick.cleared && tick.value != tick.expected {
			return errors.New("V3_PARENT_ORACLE_TICK_MISMATCH")
		}
	}
	return nil
}
