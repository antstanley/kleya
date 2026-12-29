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
        "Remote machines, shared encrypted folders and one set of tools for you and your coding agents, without SSH, open ports or a VPN.",
      components: {
        MarkdownContent: "./src/components/MarkdownContent.astro",
      },
      customCss: ["./src/styles/custom.css"],
      head: [
        {
          tag: "style",
          content:
            '#starlight__sidebar a[aria-current="page"],#starlight__sidebar a[aria-current="page"]:focus,#starlight__sidebar a[aria-current="page"]:hover{background-color:transparent;color:var(--sl-color-white)}',
        },
      ],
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
            { slug: "guides/nodes" },
            { slug: "guides/spaces" },
            { slug: "guides/library" },
            { slug: "guides/capabilities" },
            { slug: "guides/networking" },
            { slug: "guides/credentials" },
            { slug: "guides/aws-setup" },
          ],
        },
        {
          label: "Reference",
          items: [
            { slug: "reference/configuration" },
            { slug: "reference/cli" },
            { slug: "reference/troubleshooting" },
            { slug: "reference/e2e-aws" },
          ],
        },
      ],
    }),
  ],
});
