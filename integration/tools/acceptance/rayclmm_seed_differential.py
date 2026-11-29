#!/usr/bin/env python3
"""Run the Raydium CLMM seed differential checks."""

from rayclmm_differential import run_differential


if __name__ == '__main__':
    raise SystemExit(run_differential(('rayclmm-seed',)))
