export default {
  worker: {
    name: "getmonarr",
    compatibilityDate: "2026-12-07",
    domains: ["getmonarr.com", "www.getmonarr.com"],
    assets: {
      htmlHandling: "auto-trailing-slash",
      notFoundHandling: "404-page",
    },
    observability: {
      enabled: true,
      traces: {
        enabled: true,
      },
    },
  },
};
