.PHONY: all build install uninstall

PREFIX ?= /usr/local
BIN := target/release/myterminal-mt

# `make` builds the optimized binary as your user.
all: build

build:
	cargo build --release --locked --offline || cargo build --release --locked

# `sudo make install` only copies files (so cargo never runs as root):
# the binary as $(PREFIX)/bin/mt, and a desktop entry so app launchers list it.
install:
	@test -f $(BIN) || { echo "No build found. Run 'make' first (without sudo)."; exit 1; }
	install -Dm755 $(BIN) $(DESTDIR)$(PREFIX)/bin/mt
	install -Dm644 mt.desktop $(DESTDIR)$(PREFIX)/share/applications/mt.desktop
	-command -v update-desktop-database >/dev/null && update-desktop-database -q $(DESTDIR)$(PREFIX)/share/applications

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/mt $(DESTDIR)$(PREFIX)/share/applications/mt.desktop
