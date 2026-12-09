// Applied before first paint so the page does not flash the wrong theme.
try {
  const t = localStorage.getItem('trueup-theme');
  document.documentElement.dataset.theme = t || (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark');
} catch { /* storage unavailable: keep the default */ }
