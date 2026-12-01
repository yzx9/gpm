<!-- SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz> -->
<!-- -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

<!-- One expandable dependency row. Shared by the grouped and flat (search)
     views so the row layout, aria, and license-text reveal live in one place.
     The license text is rendered only while expanded (v-if), so closed rows
     never pay for it — the page's primary scale control. -->

<script setup lang="ts">
import type { LicensePackage } from "@/components/about/data";
import BaseButton from "@/components/base/BaseButton.vue";
import BaseIcon from "@/components/base/BaseIcon.vue";
import { ChevronDown, ChevronRight } from "@lucide/vue";
import { useI18n } from "vue-i18n";

defineProps<{ pkg: LicensePackage; expanded: boolean }>();
const emit = defineEmits<{ (e: "toggle"): void }>();
const { t } = useI18n();
</script>

<template>
  <li>
    <BaseButton
      variant="link"
      size="sm"
      block
      class="pkg-row"
      :aria-expanded="expanded"
      :aria-label="t('about.licenses.expandAria', { name: pkg.name })"
      @click="emit('toggle')"
    >
      <span class="pkg-name">{{ pkg.name }}</span>
      <span class="pkg-version">{{ pkg.version }}</span>
      <span class="pkg-eco">{{ pkg.ecosystem }}</span>
      <BaseIcon :icon="expanded ? ChevronDown : ChevronRight" :size="14" />
    </BaseButton>
    <pre v-if="expanded" class="license-text">{{
      pkg.licenseText || t("about.licenses.noLicenseText")
    }}</pre>
  </li>
</template>

<style scoped>
.pkg-name {
  flex: 1;
  font-size: var(--text-sm);
  overflow-wrap: anywhere;
  text-align: start;
}
.pkg-version {
  font-size: var(--text-xs);
  color: var(--color-muted, var(--color-edge));
  font-family: var(--font-mono, monospace);
}
.pkg-eco {
  font-size: var(--text-xs);
  text-transform: uppercase;
  color: var(--color-muted, var(--color-edge));
  flex-shrink: 0;
}
.license-text {
  margin: 0;
  padding: 0.7rem;
  max-height: 16rem;
  overflow: auto;
  font-size: var(--text-xs);
  line-height: 1.5;
  white-space: pre-wrap;
  word-break: break-word;
  background: var(--color-hover);
  font-family: var(--font-mono, monospace);
}
</style>
