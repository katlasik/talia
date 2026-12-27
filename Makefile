.PHONY: services api web lint test

services: ## Postgres and Mailpit
	docker compose up -d db mailpit

api: ## API on :8080
	cd api && set -a && . ../.env && set +a && cargo run

web: ## Website with live reload on :4321
	cd web && npm run dev

lint: ## Formatting and linters
	cd api && cargo fmt --check
	cd api && cargo clippy --all-targets --locked -- -D warnings
	cd web && npm run lint

test: ## API tests (need `make services`), type check and site build
	cd api && DATABASE_URL=postgres://talia:talia@localhost:5440/talia cargo test
	cd web && npm run build
