#!/bin/bash
# Sets up macrdp-server for one user: config, log folder, login agents
# (the server and its menu bar icon).
# Run as root: setup-user.sh <username>
# Keeps an existing config; a new config gets a random password until the
# user chooses one (postinstall asks).
set -euo pipefail

USER_NAME="${1:?usage: setup-user.sh <username>}"
LABEL="com.macrdp.server"
BIN="/Applications/macrdp.app/Contents/MacOS/macrdp-server"
SHARE="/usr/local/share/macrdp"

USER_ID=$(id -u "$USER_NAME")
USER_GROUP=$(id -gn "$USER_NAME")
USER_HOME=$(dscl . -read "/Users/$USER_NAME" NFSHomeDirectory | awk '{print $2}')

CONFIG_DIR="$USER_HOME/.config/macrdp"
CONFIG="$CONFIG_DIR/config.toml"
LOG_DIR="$USER_HOME/Library/Logs/macrdp"
AGENT_DIR="$USER_HOME/Library/LaunchAgents"
PLIST="$AGENT_DIR/$LABEL.plist"
MENU_LABEL="com.macrdp.menubar"
MENU_PLIST="$AGENT_DIR/$MENU_LABEL.plist"

install -d -o "$USER_NAME" -g "$USER_GROUP" -m 755 "$USER_HOME/.config"
install -d -o "$USER_NAME" -g "$USER_GROUP" -m 700 "$CONFIG_DIR" "$LOG_DIR"
install -d -o "$USER_NAME" -g "$USER_GROUP" -m 755 "$AGENT_DIR"

NEW_PASSWORD=""
if [ ! -f "$CONFIG" ]; then
    # Read a fixed amount first: `tr </dev/urandom | head` kills tr with SIGPIPE,
    # which pipefail + set -e turned into a failed install on every fresh Mac
    NEW_PASSWORD=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-HJ-NP-Za-km-z2-9' | cut -c 1-16)
    if [ ${#NEW_PASSWORD} -lt 16 ]; then
        echo "macrdp: couldn't generate a password" >&2
        exit 1
    fi
    sed -e "s/__USERNAME__/$USER_NAME/" -e "s/__PASSWORD__/$NEW_PASSWORD/" \
        "$SHARE/config.template.toml" > "$CONFIG"
    chown "$USER_NAME:$USER_GROUP" "$CONFIG"
    chmod 600 "$CONFIG"
fi

cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>$LABEL</string>
	<key>ProgramArguments</key>
	<array>
		<string>$BIN</string>
	</array>
	<key>WorkingDirectory</key>
	<string>$LOG_DIR</string>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>10</integer>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardOutPath</key>
	<string>$LOG_DIR/stdout.log</string>
	<key>StandardErrorPath</key>
	<string>$LOG_DIR/stderr.log</string>
</dict>
</plist>
EOF
# The menu bar icon is a separate agent, so it can restart a server that hangs
cat > "$MENU_PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>$MENU_LABEL</string>
	<key>ProgramArguments</key>
	<array>
		<string>$BIN</string>
		<string>--menu-bar</string>
	</array>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>10</integer>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
EOF
chown "$USER_NAME:$USER_GROUP" "$PLIST" "$MENU_PLIST"
chmod 644 "$PLIST" "$MENU_PLIST"

# Start it now if the user is logged in; otherwise it starts at their next login.
# Never fatal: the agent is installed either way.
if launchctl print "gui/$USER_ID" >/dev/null 2>&1; then
    launchctl bootout "gui/$USER_ID/$LABEL" 2>/dev/null || true
    # If the old job is somehow still loaded, restart it in place instead
    if ! launchctl bootstrap "gui/$USER_ID" "$PLIST" 2>/dev/null \
        && ! launchctl kickstart -k "gui/$USER_ID/$LABEL" 2>/dev/null; then
        echo "macrdp: couldn't start it for $USER_NAME now; it starts at their next login" >&2
    fi
    launchctl bootout "gui/$USER_ID/$MENU_LABEL" 2>/dev/null || true
    launchctl bootstrap "gui/$USER_ID" "$MENU_PLIST" 2>/dev/null \
        || launchctl kickstart -k "gui/$USER_ID/$MENU_LABEL" 2>/dev/null || true
fi

if [ -n "$NEW_PASSWORD" ]; then
    echo "macrdp: created $CONFIG for $USER_NAME (password is in that file)"
fi
# Tell the caller a new config was made (postinstall then asks for a password).
(umask 077; printf '%s' "$NEW_PASSWORD" > "/var/tmp/macrdp-newpw.$USER_ID") 2>/dev/null || true
