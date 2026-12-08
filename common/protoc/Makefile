CARGO := $(HOME)/.cargo/bin/cargo +1.90.0
export PATH := $(HOME)/.cargo/bin:$(PATH)
.PHONY: generate check
# protoc 3.21.12, protoc-gen-go 1.30.0 and protoc-gen-go-grpc 1.5.1.
generate:
	protoc -I proto --go_out=golang --go_opt=module=xone/common/protoc/golang proto/dex/v1/state.proto proto/dex/v1/state_control.proto
	protoc -I proto --go-grpc_out=golang --go-grpc_opt=module=xone/common/protoc/golang proto/dex/v1/state_control.proto
	$(CARGO) run --locked --manifest-path generator/Cargo.toml
check:
	python3 check.py
