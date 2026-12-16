_default:
  @just --list

alias t:=test
test:
  cargo test

alias r:=run
run:
  cargo run

alias i:=install
install:
  cargo install --path .