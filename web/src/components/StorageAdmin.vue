<script setup lang="ts">
import { ref } from "vue";
import PoolAdmin from "./PoolAdmin.vue";
import BackendAdmin from "./BackendAdmin.vue";
import AllocationAdmin from "./AllocationAdmin.vue";
import RootAdmin from "./RootAdmin.vue";
import WakeScheduleAdmin from "./WakeScheduleAdmin.vue";
const sections: Record<string, string> = {
  roots: "Roots",
  pools: "Pools",
  backends: "Backends",
  allocations: "Allocations",
  wake: "Wake window",
};
const tab = ref("roots");
</script>
<template>
  <h1>Storage administration</h1>
  <p class="muted">Provision storage and control service-wide capacity.</p>
  <nav class="tabs" aria-label="Storage administration sections">
    <button
      v-for="(label, item) in sections"
      :key="item"
      class="quiet"
      :aria-pressed="tab === item"
      @click="tab = item"
    >
      {{ label }}
    </button>
  </nav>
  <RootAdmin v-if="tab === 'roots'" /><PoolAdmin
    v-else-if="tab === 'pools'"
  /><BackendAdmin v-else-if="tab === 'backends'" /><WakeScheduleAdmin
    v-else-if="tab === 'wake'"
  /><AllocationAdmin v-else />
</template>
