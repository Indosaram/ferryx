-- Ferryx no longer ships or installs an agent runtime: the hub uses the agent installed on the
-- computer, so the marker for the shipped one and the record of a failed install go.
UPDATE hub_meta
   SET value = json_remove(value, '$."omo-compatible"')
 WHERE key = 'supervisor_harness_bins'
   AND json_valid(value)
   AND json_extract(value, '$."omo-compatible"') = '@bundled';

DELETE FROM hub_meta WHERE key = 'supervisor_mhc_install_failed';
