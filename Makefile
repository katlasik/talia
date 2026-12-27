.PHONY: services api web lint test test-api test-web

services: ## Postgres, the Firestore emulator and Mailpit
	docker compose up -d --wait db firestore mailpit

api: ## API on :8080
	cd api && set -a && . ../.env && set +a && cargo run

web: ## Website with live reload on :4321
	cd web && npm run dev

lint: ## Formatting and linters
	cd api && cargo fmt --check
	cd api && cargo clippy --all-targets --locked -- -D warnings
	cd web && npm run lint

test: test-api test-web ## Everything; `make -j2 test` runs both parts at once

test-api: ## API tests (need `make services`)
	cd api && DATABASE_URL=postgres://talia:talia@localhost:5440/talia FIRESTORE_EMULATOR_HOST=localhost:8085 cargo test

test-web: ## Type check and site build
	cd web && npm run build
