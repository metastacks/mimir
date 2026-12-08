# Mimir macOS Signed Application Bundle
# Usage:
#   make -C macos icons    - Generate AppIcon.icns from SVG
#   make -C macos app      - Build & sign release Mimir.app bundle
#   make -C macos install  - Build, sign, and install to /Applications/Mimir.app
#   make -C macos run      - Build, sign, and launch Mimir.app
#   make -C macos verify   - Inspect signature & entitlements of /Applications/Mimir.app
#   make -C macos clean    - Remove generated build artifacts

.PHONY: icons app install run verify clean

APP_NAME := Mimir
BUILD_DIR := build
ICONSET_DIR := icons/AppIcon.iconset
ICNS_FILE := icons/AppIcon.icns
BUILD_MODE ?= release

icons:
	@bash scripts/gen-icons.sh

app: icons
	@BUILD_MODE=$(BUILD_MODE) SIGN_IDENTITY="$(SIGN_IDENTITY)" bash scripts/build-app.sh

install: app
	@echo "Installing $(APP_NAME).app to /Applications..."
	-@pkill -f '$(APP_NAME).app/Contents/MacOS/mimir' 2>/dev/null || true
	-@pkill -f '$(APP_NAME).app/Contents/MacOS/mimird' 2>/dev/null || true
	@sleep 0.4
	rm -rf /Applications/$(APP_NAME).app
	cp -R $(BUILD_DIR)/$(APP_NAME).app /Applications/$(APP_NAME).app
	/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/$(APP_NAME).app
	@echo "Installed /Applications/$(APP_NAME).app (mimir client + mimird daemon; the next launch auto-starts the fresh daemon)"

run: app
	@echo "Launching $(BUILD_DIR)/$(APP_NAME).app..."
	open $(BUILD_DIR)/$(APP_NAME).app

verify:
	codesign --verify --deep --strict --verbose=2 /Applications/$(APP_NAME).app
	codesign -dv --entitlements - /Applications/$(APP_NAME).app

clean:
	rm -rf $(BUILD_DIR) $(ICONSET_DIR) $(ICNS_FILE)
