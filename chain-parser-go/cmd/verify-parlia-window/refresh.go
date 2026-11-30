package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"syscall"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"golang.org/x/sync/errgroup"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/rpc"
)

func refreshProof(ctx context.Context, path, endpoint string, height uint64, anchor common.Hash, interval time.Duration) error {
	u, err := url.Parse(endpoint)
	if err != nil || u.Scheme != "https" || u.Hostname() == "" || u.User != nil || u.Fragment != "" ||
		height == 0 || anchor == (common.Hash{}) || interval < 0 || interval > 0 && interval < time.Second {
		return errors.New("PARLIA_REFRESH_ARGUMENTS")
	}
	client := rpc.New([]string{endpoint}, 10*time.Second, 16<<20)
	defer client.HTTP.CloseIdleConnections()
	for {
		report, err := refreshWindow(ctx, client, path, height, anchor)
		if ctx.Err() != nil {
			return nil
		}
		if err == nil {
			if err := json.NewEncoder(os.Stdout).Encode(report); err != nil {
				return err
			}
		} else {
			if interval == 0 {
				return err
			}
			fmt.Fprintf(os.Stderr, "Parlia refresh: %v\n", err)
		}
		if interval == 0 {
			return nil
		}
		timer := time.NewTimer(interval)
		select {
		case <-ctx.Done():
			timer.Stop()
			return nil
		case <-timer.C:
		}
	}
}

func refreshWindow(ctx context.Context, client *rpc.Client, path string, height uint64, anchor common.Hash) (evm.ParliaWindow, error) {
	var previous evm.ParliaWindow
	lock, err := os.OpenFile(path+".lock", os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return previous, err
	}
	defer lock.Close()
	if err := syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		return previous, errors.New("PARLIA_REFRESH_BUSY")
	}
	data, err := evm.ReadParliaProof(path)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return previous, err
	}
	first := height
	var prefix [][]byte
	if len(data) != 0 {
		previous, err = evm.VerifyParliaWindow(ctx, bytes.NewReader(data), anchor)
		if err != nil {
			return evm.ParliaWindow{}, err
		}
		if previous.Anchor.Height != height {
			return evm.ParliaWindow{}, errors.New("PARLIA_REFRESH_ANCHOR_HEIGHT")
		}
		first = previous.Finalized.Height + 1
		prefix = bytes.SplitN(data, []byte{'\n'}, int(first-height)+1)[:first-height]
	}
	head, err := parliaRPCHeader(ctx, client, "finalized")
	if err != nil {
		return previous, err
	}
	tip, err := strconv.ParseUint(head.Block.Number[2:], 16, 64)
	if err != nil || tip < height || tip-height >= evm.MaxParliaWindowHeaders {
		return previous, errors.New("PARLIA_REFRESH_WINDOW")
	}
	if tip <= previous.Tip.Height {
		return previous, nil
	}
	lines := make([][]byte, tip-height+1)
	copy(lines, prefix)
	group, fetch := errgroup.WithContext(ctx)
	group.SetLimit(8)
	for number := first; number <= tip; number++ {
		group.Go(func() error {
			tag := fmt.Sprintf("0x%x", number)
			commitment, err := parliaRPCHeader(fetch, client, tag)
			if err != nil {
				return err
			}
			if commitment.Block.Number != tag {
				return errors.New("PARLIA_REFRESH_BLOCK_NUMBER")
			}
			lines[number-height] = commitment.header
			return nil
		})
	}
	if err := group.Wait(); err != nil {
		return previous, err
	}
	data = append(bytes.Join(lines, []byte{'\n'}), '\n')
	current, err := evm.VerifyParliaWindow(ctx, bytes.NewReader(data), anchor)
	if err != nil {
		return previous, err
	}
	if current.Tip.Hash.Hex() != head.Block.Hash || current.Anchor.Height != height ||
		previous.Finalized.Height != 0 && !current.CoversFinalizedReference(previous.FinalizedReference()) {
		return previous, errors.New("PARLIA_REFRESH_FINALITY_CONFLICT")
	}
	if current.Finalized.Height <= previous.Finalized.Height {
		return previous, nil
	}
	if err := installWindow(ctx, path, data); err != nil {
		return previous, err
	}
	return current, nil
}

type fetchedParliaHeader struct {
	Block  evm.RawBlock
	header []byte
}

func parliaRPCHeader(ctx context.Context, client *rpc.Client, tag string) (fetchedParliaHeader, error) {
	var raw json.RawMessage
	if err := client.Call(ctx, "eth_getBlockByNumber", []any{tag, false}, &raw); err != nil {
		return fetchedParliaHeader{}, err
	}
	commitment, err := evm.VerifyChainHeaderJSON(ctx, "evm:56", raw)
	if err != nil {
		return fetchedParliaHeader{}, err
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return fetchedParliaHeader{}, err
	}
	delete(fields, "transactions")
	delete(fields, "uncles")
	header, err := json.Marshal(fields)
	return fetchedParliaHeader{Block: commitment.Block, header: header}, err
}

func installWindow(ctx context.Context, path string, data []byte) error {
	parent, err := os.Open(filepath.Dir(path))
	if err != nil {
		return err
	}
	defer parent.Close()
	tmp, err := os.CreateTemp(filepath.Dir(path), ".parlia-update-")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	_, writeErr := tmp.Write(data)
	if writeErr == nil {
		writeErr = tmp.Sync()
	}
	if err := errors.Join(writeErr, tmp.Close(), ctx.Err()); err != nil {
		return err
	}
	if err := os.Rename(tmp.Name(), path); err != nil {
		return err
	}
	return parent.Sync()
}
