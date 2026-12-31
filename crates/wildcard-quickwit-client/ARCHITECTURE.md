# Quickwit transport

A hot search needs results from Quickwit without accepting unbounded input. The client encodes a request and checks the response before returning decoded data.

## State and failures

The caller selects the endpoint and owns the search. A transport or decoding error leaves that part of the search unresolved.

[Implementation](src/lib.rs) · [Package manifest](Cargo.toml)
