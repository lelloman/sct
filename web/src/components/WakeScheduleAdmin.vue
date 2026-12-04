<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import type { WakeSchedule } from "../generated/api";
import { api, errorMessage } from "../api";

const DAY = 1440;
const schedule = ref<WakeSchedule | null>(null);
const limited = ref(false);
const start = ref("03:00");
const end = ref("05:00");
const busy = ref(false);
const error = ref("");
const message = ref("");

// The window is stored in UTC; this browser's current offset converts it.
// Daylight-saving changes move the local times by an hour, never the window.
const offset = new Date().getTimezoneOffset(); // UTC minus local, in minutes
const wrap = (minutes: number) => ((minutes % DAY) + DAY) % DAY;
const toMinutes = (time: string) => {
  const [hours, minutes] = time.split(":").map(Number);
  return hours * 60 + minutes;
};
const toTime = (minutes: number) =>
  `${String(Math.floor(minutes / 60)).padStart(2, "0")}:${String(minutes % 60).padStart(2, "0")}`;

const startUtc = computed(() => wrap(toMinutes(start.value) + offset));
// Equal start and end means the whole day.
const duration = computed(
  () => wrap(toMinutes(end.value) - toMinutes(start.value)) || DAY,
);
const utcSummary = computed(
  () =>
    `${toTime(startUtc.value)}–${toTime(wrap(startUtc.value + duration.value))} UTC`,
);
const status = computed(() => {
  const window = schedule.value?.window;
  if (!window) return "No window: any request wakes the storage.";
  const now = new Date();
  const minute = now.getUTCHours() * 60 + now.getUTCMinutes();
  const since = wrap(minute - window.start_minute_utc);
  if (since < window.duration_minutes)
    return `The window is open for another ${hours(window.duration_minutes - since)}.`;
  return `The next window opens in ${hours(DAY - since)}.`;
});
function hours(minutes: number): string {
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  return h ? `${h} h ${m} min` : `${m} min`;
}

async function run(work: () => Promise<void>) {
  busy.value = true;
  error.value = "";
  message.value = "";
  try {
    await work();
  } catch (failure) {
    error.value = errorMessage(failure);
  } finally {
    busy.value = false;
  }
}
function show(value: WakeSchedule) {
  schedule.value = value;
  limited.value = value.window !== null;
  if (value.window) {
    const local = wrap(value.window.start_minute_utc - offset);
    start.value = toTime(local);
    end.value = toTime(wrap(local + value.window.duration_minutes));
  }
}
async function load() {
  show(await api<WakeSchedule>("/api/v1/wake-schedule"));
}
async function save() {
  if (!schedule.value) return;
  const current = schedule.value;
  await run(async () => {
    show(
      await api<WakeSchedule>("/api/v1/admin/wake-schedule", "PUT", {
        expected_revision: current.revision,
        window: limited.value
          ? {
              start_minute_utc: startUtc.value,
              duration_minutes: duration.value,
            }
          : null,
      }),
    );
    message.value = "Wake window saved.";
  });
}
onMounted(() => void run(load));
</script>
<template>
  <section class="panel" :aria-busy="busy">
    <div class="row">
      <h2>Storage wake window</h2>
      <button class="quiet" :disabled="busy" @click="run(load)">
        Refresh window
      </button>
    </div>
    <p>
      Storage that sleeps is woken on demand. Scheduled work such as backups
      marks its requests as deferrable: outside this daily window, while the
      storage sleeps, those requests are told how long to wait instead of waking
      it. Interactive use, restores and anything not marked deferrable always
      wake the storage, and deferrable work runs whenever it is already awake.
    </p>
    <p v-if="error" class="notice error" role="alert">{{ error }}</p>
    <p v-if="message" class="notice success" role="status">{{ message }}</p>
    <p v-if="schedule" class="muted" data-testid="wake-status">{{ status }}</p>
    <form v-if="schedule" class="stack" @submit.prevent="save">
      <label
        ><input v-model="limited" type="checkbox" :disabled="busy" /> Limit
        deferrable work to a daily window</label
      >
      <div v-if="limited" class="form-grid">
        <label
          >Opens at (local time)<input
            v-model="start"
            type="time"
            step="60"
            required
            :disabled="busy" /></label
        ><label
          >Closes at (local time)<input
            v-model="end"
            type="time"
            step="60"
            required
            :disabled="busy"
        /></label>
      </div>
      <p v-if="limited" class="muted">
        Stored as {{ utcSummary }}. A window may cross midnight; equal times
        mean the whole day. Work already running when the window closes is not
        interrupted.
      </p>
      <div class="actions">
        <button :disabled="busy">Save wake window</button>
      </div>
    </form>
  </section>
</template>
