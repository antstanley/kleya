import type { APIRoute, GetStaticPaths } from "astro";
import { getCollection } from "astro:content";
import { docToMarkdown, isDocumentationPage } from "../lib/markdown";

// Serve every documentation page as raw Markdown at `/<slug>.md` (for example
// `/getting-started.md`, `/guides/nodes.md`, `/reference/cli.md`). Indexed by `/llms.txt`.
export const getStaticPaths: GetStaticPaths = async () => {
  const docs = (await getCollection("docs")).filter(isDocumentationPage);
  return docs.map((doc) => ({
    params: { slug: doc.id },
    props: { doc },
  }));
};

export const GET: APIRoute = ({ props }) => {
  return new Response(docToMarkdown(props.doc), {
    headers: {
      "Content-Type": "text/markdown; charset=utf-8",
    },
  });
};
