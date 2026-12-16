import { describe, expect, test } from "vitest";
import { SseParser } from "./sse.js";

describe("SseParser", () => {
  test("a frame split mid-line across chunks is parsed once whole", () => {
    const parser = new SseParser();

    expect(parser.push("id: 5.17.-\nev")).toEqual([]);
    expect(parser.push('ent: report_ready\ndata: {"report_')).toEqual([]);
    expect(
      parser.push('id":"21000000-0000-4000-8000-000000000001"}\n\n'),
    ).toEqual([
      {
        id: "5.17.-",
        event: "report_ready",
        data: '{"report_id":"21000000-0000-4000-8000-000000000001"}',
      },
    ]);
  });

  test("a chunk holding one and a half frames yields the first and keeps the rest", () => {
    const parser = new SseParser();

    expect(
      parser.push(
        'id: 5.17.18\nevent: report_completed\ndata: {"event_id":"31000000-0000-4000-8000-000000000001"}\n\n' +
          "id: 5.-.18\nevent: cursor_",
      ),
    ).toEqual([
      {
        id: "5.17.18",
        event: "report_completed",
        data: '{"event_id":"31000000-0000-4000-8000-000000000001"}',
      },
    ]);
    expect(parser.push('reset\ndata: {"consumer":"my_reports"}\n\n')).toEqual([
      {
        id: "5.-.18",
        event: "cursor_reset",
        data: '{"consumer":"my_reports"}',
      },
    ]);
  });

  test("a keep-alive comment yields no record", () => {
    const parser = new SseParser();

    expect(parser.push(":\n\n")).toEqual([]);
  });
});
