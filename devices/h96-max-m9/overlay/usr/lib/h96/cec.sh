# What the CEC scripts share: the adapter, the name the TV lists this device by, and how
# a command claims an address on the bus. A script sources this file.
#
# CEC caps the OSD name at 14 characters. cec-ctl leaves the adapter configured between
# invocations, so later calls use the address claimed here. Flags are validated on
# hardware; override CEC_DEV or OSD_NAME if the defaults do not suit.
CEC_DEV=${CEC_DEV:-/dev/cec0}
OSD_NAME=${OSD_NAME:-H96 MAX M9}

# Configure the adapter as a Playback device. The kernel fills its physical address from
# the connected sink's EDID.
claim_playback() {
	cec-ctl -d "$CEC_DEV" --playback --osd-name "$OSD_NAME" >/dev/null
}
