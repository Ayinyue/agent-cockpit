/* Startup-only timing marker: runs before the app bundle. */
window.__BOOT_TIME = {
  origin: Math.round(performance.timeOrigin),
  now: Math.round(performance.now())
};
