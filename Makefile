# frogterm - reTerminal E1002 photo + weather + calendar frame
#
# Everything runs inside the frogterm-dev Docker image (see Dockerfile);
# the host needs only Docker, make and (for flashing) usbipd-win.

IMAGE  := frogterm-dev
CONFIG ?= config.toml
TTY    := $(shell [ -t 0 ] && echo -t)

# Run as the host user so build output stays yours; caches live in the repo (gitignored).
DOCKER_RUN := docker run --rm -i $(TTY) --init \
	-v "$(CURDIR)":/work -w /work \
	-u $(shell id -u):$(shell id -g) -e HOME=/tmp \
	-e CARGO_HOME=/work/.cargo-docker \
	-e CARGO_TARGET_DIR=/work/build/target
DOCKER := $(DOCKER_RUN) $(IMAGE)
# ...with the X server of WSLg / the Linux desktop, for the emulator window, and
# the host's network for its settings page
DOCKER_X11 := $(DOCKER_RUN) --network host -e DISPLAY=$(DISPLAY) -v /tmp/.X11-unix:/tmp/.X11-unix $(IMAGE)

PC := cargo run --release -q -p frogterm-pc --

FEATURES     ?=
# The firmware's version, baked into firmware.bin: the count of commits
# pushed to GitHub (origin/main), as CI numbers the releases
FT_VERSION   ?= $(shell git rev-list --count origin/main 2>/dev/null || echo dev)
ELF          := build/target/xtensa-esp32s3-espidf/release/frogterm
# The bootloader ESP-IDF builds with sdkconfig.defaults (rollback of a failed
# update on), not espflash's own; the newest one of the builds. Cargo keeps
# build-script output in build/esp-idf-sys/<hash>/out (Rust 1.100), older
# cargo in build/esp-idf-sys-<hash>/out: either.
BOOTLOADER    = $$(ls -t build/target/xtensa-esp32s3-espidf/release/build/esp-idf-sys/*/out/build/bootloader/bootloader.bin \
	build/target/xtensa-esp32s3-espidf/release/build/esp-idf-sys-*/out/build/bootloader/bootloader.bin 2>/dev/null | head -1)
# The app goes to factory; otadata is erased, so the firmware just flashed runs
IMAGE_ARGS   := --chip esp32s3 --flash-size 32mb --partition-table firmware/partitions.csv --target-app-partition factory
USBIPD       ?= $(shell command -v usbipd.exe 2>/dev/null || echo "/mnt/c/Program Files/usbipd-win/usbipd.exe")
USBIPD_BUSID ?=

.PHONY: all firmware flash settings monitor press send log image tests emulator pc-check clean help

all: firmware

# Firmware for the reTerminal, without settings (the device keeps its own; no
# secrets in the files): build/frogterm.bin, the app (written at 0x10000, keeps
# the device's settings), and build/frogterm-full.bin, bootloader + partition
# table + app for a first install at 0x0 (erases the settings).
firmware: image
	$(DOCKER) sh -c 'cd firmware && FT_VERSION="$(FT_VERSION)" cargo build --release $(if $(FEATURES),--features "$(FEATURES)")'
	$(DOCKER) sh -c 'bl=$(BOOTLOADER); [ -n "$$bl" ] || { echo "no bootloader.bin from esp-idf-sys in build/target" >&2; exit 2; }; espflash save-image $(IMAGE_ARGS) --bootloader "$$bl" $(ELF) build/frogterm.bin \
		&& espflash save-image $(IMAGE_ARGS) --bootloader "$$bl" --merge --skip-padding $(ELF) build/frogterm-full.bin'
	@ls -l build/frogterm.bin build/frogterm-full.bin

# Serial port of the reTerminal in WSL; attaches it with usbipd-win if needed.
FIND_PORT = port="$(PORT)"; \
	[ -n "$$port" ] || port=$$(ls /dev/ttyACM* /dev/ttyUSB* 2>/dev/null | head -1); \
	if [ -z "$$port" ]; then \
		if [ -z "$(USBIPD_BUSID)" ]; then \
			echo "reTerminal is not attached to WSL. Find its BUSID with:"; \
			echo "  \"$(USBIPD)\" list"; \
			echo "then run: make $@ USBIPD_BUSID=<busid>"; exit 2; fi; \
		"$(USBIPD)" attach --wsl --busid $(USBIPD_BUSID) || exit 2; \
		for i in 1 2 3 4 5 6 7 8 9 10; do \
			port=$$(ls /dev/ttyACM* /dev/ttyUSB* 2>/dev/null | head -1); [ -n "$$port" ] && break; sleep 1; done; \
	fi; \
	[ -n "$$port" ] || { echo "no serial device appeared in WSL"; exit 2; }

DOCKER_DEV = docker run --rm -i $(TTY) --init -v "$(CURDIR)":/work -w /work \
	-u $(shell id -u):$(shell id -g) -e HOME=/tmp \
	--device $$port --group-add $$(stat -c %g $$port) $(IMAGE)

# Flashing writes the firmware only: the device keeps its settings (NVS).
flash: firmware
	@$(FIND_PORT); echo "flashing via $$port"; bl=$(BOOTLOADER); \
	$(DOCKER_DEV) espflash flash $(IMAGE_ARGS) --bootloader "$$bl" --erase-parts otadata --port $$port $(ELF)

# $(CONFIG) into the device's settings, over the serial port (no flashing, no
# reset): sent at the device's next wake (its timer, or press a button); the
# device checks it and keeps its own settings if it cannot run on it
settings:
	@[ -f "$(CONFIG)" ] || { echo "$(CONFIG) not found: cp config.example.toml config.toml and edit it"; exit 2; }
	@$(FIND_PORT); $(DOCKER_DEV) python3 tools/console.py --port $$port settings "$(CONFIG)" $(if $(SECS),--secs $(SECS)) $(if $(RESET),--reset)

monitor:
	@$(FIND_PORT); $(DOCKER_DEV) espflash monitor --chip esp32s3 --port $$port --elf $(ELF)

# Testing over the serial port (tools/console.py): BUTTON=green|next|previous|
# "hold green"|"hold next"; SECS: how long to show the log.
# press: reset the chip and press BUTTON as the waking button, show the log until it sleeps
# send:  press BUTTON now (the device must be awake), or once a log line has
#        WHEN; BUTTON="a;b" sends a, then b; log: the log, no reset
press send:
	@$(FIND_PORT); $(DOCKER_DEV) python3 tools/console.py --port $$port $@ "$(BUTTON)" $(if $(SECS),--secs $(SECS)) $(if $(WHEN),--when "$(WHEN)")
log:
	@$(FIND_PORT); $(DOCKER_DEV) python3 tools/console.py --port $$port log $(if $(SECS),--secs $(SECS))

# Rebuild the image only when the Dockerfile changes (stamp file in build/).
image: build/.image-stamp

build/.image-stamp: Dockerfile
	GITHUB_TOKEN="$$(gh auth token 2>/dev/null)" \
		docker buildx build --load -q --secret id=github_token,env=GITHUB_TOKEN -t $(IMAGE) . >/dev/null
	@mkdir -p build && touch $@

tests: image
	$(DOCKER) cargo test --workspace

# The device on the PC (the firmware's wake logic) in a window with its three
# buttons; out/ is its flash. ARGS=--once: no window, one wake -> out/screen.png
# Without a usable $(CONFIG) it starts in settings mode: the settings page on
# port 8080 (the host's network, so the browser reaches it) writes it.
emulator: image
	$(DOCKER_X11) $(PC) emulator --config "$(CONFIG)" --out out $(ARGS)

# Check the Google album: ALBUM=<link>, or album_url from $(CONFIG)
pc-check: image
	$(DOCKER) $(PC) check $(ALBUM) --config "$(CONFIG)" --out out $(ARGS)

clean:
	rm -rf build out target .cargo-docker firmware/target

help:
	@echo "make            build the firmware -> build/frogterm.bin (in Docker)"
	@echo "make flash      flash the reTerminal [USBIPD_BUSID=<id>] [PORT=/dev/ttyACM0] [FEATURES=bars]"
	@echo "make settings   copy $(CONFIG) into the device's settings at its next wake (serial port; no flash; RESET=1: reset it to wake it now)"
	@echo "                hold green 10 s on the device: settings page on its Wi-Fi frogterm-setup"
	@echo "make monitor    serial log of the reTerminal"
	@echo "make press      BUTTON=green|next|previous|'hold green'|'hold next': reset + that button, then the log"
	@echo "make send       BUTTON=...: that button now (device awake); make log [SECS=60]: the log"
	@echo "make tests      run all unit tests"
	@echo "make emulator   the device in a window: click its 3 buttons (flash in out/)"
	@echo "                [ARGS=--no-rest] no panel rest between refreshes"
	@echo "                [ARGS='--once next'] no window: one wake (green|next|previous|hold-green|hold-next) -> out/screen.png"
	@echo "                hold green 10 s: settings page (http://localhost:8080/)"
	@echo "make pc-check   check the Google album [ALBUM=<link>] [ARGS='--index 3']"
	@echo "make clean      remove build output and caches"
