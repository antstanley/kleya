// @ts-check
import starlight from "@astrojs/starlight";
import { defineConfig, passthroughImageService } from "astro/config";

// https://astro.build/config
export default defineConfig({
  site: "https://kleya.dev",
  // Ship SVG/static assets directly without requiring native Sharp bindings inside
  // the blogwright Lambda MicroVM builder.
  image: { service: passthroughImageService() },
  integrations: [
    starlight({
      title: "kleya",
      description:
        "Modular, post-quantum-secured remote development Nodes and encrypted, sparse S3-backed Spaces over outbound iroh QUIC tunnels.",
      components: {
        MarkdownContent: "./src/components/MarkdownContent.astro",
      },
      logo: {
        light: "./src/assets/logo-light.svg",
        dark: "./src/assets/logo-dark.svg",
        alt: "",
      },
      customCss: ["./src/styles/custom.css"],
      expressiveCode: {
        shiki: {
          langAlias: {
            gitignore: "text",
          },
        },
      },
      favicon: "/favicon.svg",
      social: [
        {
          icon: "github",
          label: "GitHub",
          href: "https://github.com/antstanley/kleya",
        },
      ],
      sidebar: [
        {
          label: "Start here",
          items: [{ slug: "getting-started" }, { slug: "architecture" }],
        },
        {
          label: "Guides",
          items: [
            { slug: "guides/configuration" },
            { slug: "guides/nodes" },
            { slug: "guides/spaces" },
            { slug: "guides/credentials" },
          ],
        },
        {
          label: "Reference",
          items: [
            { slug: "reference/cli" },
            { slug: "reference/troubleshooting" },
            { slug: "reference/e2e-aws" },
          ],
        },
      ],
    }),
  ],
});
