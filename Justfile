

allow:
    direnv allow

check:
    cargo c --workspace
    cargo clippy --workspace
    cargo t --workspace
    cargo sort --workspace --check
    cargo fmt --all --check

fix:
    cargo clippy --workspace --fix
    cargo sort --workspace
    cargo fmt --all

test-create:
	echo '{"url":"https://www.rustunit.com"}' | xh POST "localhost:8080/link/create" content-type:application/json Authorization:a

test-get:
    xh "localhost:8080/as9sud"
