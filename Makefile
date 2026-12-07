.PHONY: build

APP := target/Tifon.app
VERSION := 0.1.1

build:
	@test "$$(uname -s)" = Darwin || { printf '%s\n' 'make build requires macOS'; exit 1; }
	@xcrun --find actool >/dev/null
	cargo build --locked --release --bin Tifon --target-dir target
	@set -eu; \
		stage=$$(mktemp -d target/tifon-build.XXXXXX); \
		trap 'rm -rf "$$stage"' EXIT; \
		bundle="$$stage/Tifon.app"; \
		mkdir -p "$$bundle/Contents/MacOS" "$$bundle/Contents/Resources"; \
		install -m 755 target/release/Tifon "$$bundle/Contents/MacOS/Tifon"; \
		xcrun actool assets/Assets.xcassets --compile "$$bundle/Contents/Resources" \
			--platform macosx --minimum-deployment-target 11.0 --app-icon AppIcon \
			--output-partial-info-plist "$$stage/icon.plist" --output-format human-readable-text; \
		plist="$$bundle/Contents/Info.plist"; \
		cp assets/Info.plist "$$plist"; \
		pkgid=$$(cargo pkgid --locked -p tifon); \
		version=$${pkgid##*[@#]}; \
		plutil -insert CFBundleVersion -string "$$version" "$$plist"; \
		plutil -insert CFBundleShortVersionString -string "$$version" "$$plist"; \
		codesign --force --sign - "$$bundle"; \
		codesign --verify --strict "$$bundle"; \
		rm -rf "$(APP)"; \
		mv "$$bundle" "$(APP)"; \
		printf 'Built %s\n' "$(APP)"

.PHONY: publish
publish:
	@sed -E 's/^version = "[^"]+"/version = "${VERSION}"/' Cargo.toml > Cargo.toml.tmp
	@mv Cargo.toml.tmp Cargo.toml
	@cargo update -p tifon
	@git add Makefile Cargo.toml Cargo.lock
	@git commit -m "chore: release ${VERSION} 🔥"
	@git tag "v${VERSION}"
	@git-cliff -o CHANGELOG.md
	@git tag -d "v${VERSION}"
	@git add CHANGELOG.md
	@git commit --amend --no-edit
	@git tag -a "v${VERSION}" -m "release v${VERSION}"
	@git push
	@git push --tags
