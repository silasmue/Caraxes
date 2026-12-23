<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# The device's answers beside the real GSP's (2026-12-23)

Scope: driver 620.85.02 on the host and in the guest, RTX 2070 (TU106). What a user process gets from the card's own RM and GSP on the host, and what the same process gets from the device in a Linux guest. Interface facts and answers only; nothing was disassembled or decompiled.

## Facts

### The control tables of 620

- `gsp/tu10x-controls-620.85.02.tsv` has 2045 controls, `gsp/ga10x-controls-620.85.02.tsv` 2004. They come from the exported-method tables in the two images' data (`NVOC_EXPORTED_METHOD_DEF`), kept where the other image or the open tree has the same row (`caraxes/tools/gsp-controls.py`).
- All 780 controls the open 620 tree routes to GSP with a parameter struct have the open tree's size in both images. 30 more are in neither image; 28 of them are NVLink controls the images of 615 still had.
- Against 615: 53 new controls, 118 changed, 45 gone (`caraxes/abi/delta-615.71.09-620.85.02.md` for the open part).
- The note of a refusal (`chipctl::firmware_note`) now names the table of the guest's own driver. Before, a 620 guest got no note.

### Host against guest

- Method: `ctlsweep -d`, built from the 620 controls, once on the host as an unprivileged process and once in the guest; then `ctlsweep-cmp.py HOST GUEST`. Only getters, no display, I2C, lighting or link controls. Information lists were asked index by index.
- 409 requests: 320 answered the same, 52 with other data, 37 with another status.
- Not covered: privileged controls (they need root on the host) and the internal ones only a kernel driver sends.

| Difference | Verdict |
|---|---|
| `GPU_GET_FIRST_ASYNC_CE_IDX`: card 0xB (`NV2080_ENGINE_TYPE_COPY2`), device 2 | device was wrong; corrected in `chips/tu106/controls.toml` |
| `GET_ZBC_CLEAR_TABLE_SIZE` for table type 0: card `NV_OK` and an empty range, device refused | corrected, same file |
| `GPU_GET_INFO_V2` ECID, uptime, unique ids; `GSP_GET_RM_HEAP_STATS` | intended: they tell one card from another or show the host's load |
| `FB_GET_INFO_V2`, `BUS_GET_PCI_BAR_INFO`, `FB_GET_COMPBIT_STORE_INFO`, `QUERY_SCRUBBER_STATUS` | intended: the guest's own memory slice |
| `MC_GET_STATIC_INTR_TABLE`, `MC_GET_ENGINE_NOTIFICATION_INTR_VECTORS` | intended: the device has its own interrupt table |
| `BUS_GET_INFO_V2` upstream port words | the guest has no root port with a PCIe capability; 0 |
| `GSP_GET_FEATURES` bit 0 (UVM): card 1, device 0 | intended: the device replays no GPU faults |
| `GPU_GET_INFO_V2`, `BIOS_GET_INFO_V2` indices the card refuses, device `NV_OK` with 0 | open, no driver was seen to ask them |
| `GPU_GET_VPR_CAPS`, `_VPR_INFO`, `NVENC_SW_SESSION_INFO_V2`, `FB_GET_CARVEOUT_REGION_INFO`, `BUS_GET_C2C_LPWR_STATS`, four NVLink getters: card `NV_OK`, device refused | open, no guest was seen to ask them |

### The unnamed Windows controls

- A traced Windows boot asked 17 controls that only `CARAXES_ACK_UNANSWERED=1` answers (`NV_OK`, request echoed). Nine are display controls, eight are not.
- The flags in the firmware's table tell what they are: 0x2080a630 (2340 bytes) and 0x2080b201 (2444 bytes) are `CACHEABLE` and `NON_PRIVILEGED`: getters with a fixed answer.
- Read on the host with the guest's own zeroed request: both answer `NV_OK` with an object mask of 1 and one object. 0x2080a630 holds 125000, 175000 and 200000: the minimum, default and maximum power limit `nvidia-smi` prints for the card, in mW. 0x2080b201 holds 800000 (by its size a voltage in µV, not confirmed).
- The guest is told a mask of 0 instead: a card without these objects.

## Inferences

- The two getters feed power and voltage readouts, not the graphics path. With the real mask the driver would go on to ask the status controls beside them (0x2080b202 is polled already), and those have no model. They stay as they are until something needs them.
- The wrong copy-engine number is the only difference found that a driver could act on in the wrong way. No effect was measured.

## Next

- The same comparison from a Windows guest needs a Windows build of the sweep.
- The privileged getters need one run as root on the host.
