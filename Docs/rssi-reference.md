# Optional receive-level reference

The registered-radio table can show an estimated RSSI in **dBm** when the
operator has measured a suitable reference for the receiver. The same RSSI
cell shows **dBFS** by default and whenever a reference cannot be applied.
The signal bars and thresholds still use the original dBFS. This display
option leaves the RF settings, DSP and Brew RSSI reporting intact.

## Set a reference

Use a known input power, in dBm, at the receiver reference plane and the dBFS
the same station reports at that instant. The measurement requires a fixed
single-cell, single-carrier receive path. Keep the receiver, RF chain,
frequency, any attenuation, gains, sample rate, filter and digital scaling
consistent. Do not use a fixed reference with variable gain.

Set both process environment variables for the FlowStation service.

| Variable | Measured value |
| --- | --- |
| FLOWSTATION_RSSI_REFERENCE_DBM | Known input power at the receiver |
| FLOWSTATION_RSSI_REFERENCE_DBFS | Simultaneous dBFS reported by FlowStation |

Restart the service when changing the environment. The estimate adds the
difference between those measurements to each raw dBFS reading. A one-point
reference establishes the offset at one operating point. Accuracy over a
range requires measurements across that range.

The feature starts disabled on fallback, multi-cell or multi-carrier
configurations. A live configuration reload suspends the estimate until
restart. Verify or remeasure the reference before restoring it after any
receive-path change. Clearing both variables restores the default display.

## Telemetry clients

The JSON MsRssi event retains issi and rssi_dbfs. A valid estimate also
exports rssi_dbm, rssi_offset_db and rssi_dbm_mode set to
one-point-reference. Clients should render dBm only when the optional fields
are present and drop any previous estimate when they receive a raw-only
reading. Bitcode and the raw radio measurement are unchanged.
