import { TriangleAlert } from "lucide-react";
import { useHost } from "@/lib/api";

export function ReleaseBanner() {
  const { data: host } = useHost();
  const banner = host?.release.banner;
  if (!banner) return null;

  return (
    <div role="status" className="shrink-0 bg-run-soft border-b border-run/25 px-5 py-2.5 flex items-start gap-2.5">
      <TriangleAlert size={15} className="text-run shrink-0 mt-0.5" />
      <p className="text-[13px] text-ink">{banner}</p>
    </div>
  );
}
