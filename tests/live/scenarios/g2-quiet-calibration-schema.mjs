const KEYS='activity_counts,baseline_activity,baseline_state,baseline_turn,edge_counts,frames,interval_ms,native_edges,row_counts,turn_counts,version';
const ACTIVITIES=new Set(['active','idle_candidate','waiting_permission','waiting_input','retrying','running','unknown','conflict']);
const TURNS=new Set(['submitted','running','stop_candidate','ended_reported','interrupted_reported','failed_reported','unknown']);
const within=(value,min,max)=>Number.isSafeInteger(value) && value>=min && value<=max;
const counts=(values,length,max)=>Array.isArray(values) && values.length===length &&
  Array.from(values).every((value)=>within(value,0,max));
const sum=(values)=>values.reduce((total,value)=>total+value,0);

export function validQuietCalibration(value) {
  if (!value || typeof value!=='object' || Array.isArray(value) ||
      Object.keys(value).sort().join(',')!==KEYS || value.version!=='quiet_feed_calibration_v1') return false;
  if (!within(value.interval_ms,1250,2000) || value.baseline_state!=='present' ||
      !ACTIVITIES.has(value.baseline_activity) || !TURNS.has(value.baseline_turn)) return false;
  if (!within(value.frames,0,256) || !counts(value.row_counts,4,256) ||
      !counts(value.activity_counts,8,256) || !counts(value.turn_counts,7,256) ||
      !counts(value.edge_counts,7,4096) || !within(value.native_edges,0,4096)) return false;
  const present=value.row_counts[3];
  const edges=sum(value.edge_counts);
  return sum(value.row_counts)===value.frames && sum(value.activity_counts)===present &&
    sum(value.turn_counts)===present && edges<=4096 && value.native_edges<=edges;
}
