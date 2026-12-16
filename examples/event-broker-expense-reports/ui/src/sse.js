// Turns a server-sent event stream, given in chunks cut anywhere, into
// `{id, event, data}` records, one per frame. Comments (the feed's
// keep-alives) and frames without data yield nothing.
export class SseParser {
  #pending = "";
  #frame = SseParser.#emptyFrame();

  static #emptyFrame() {
    return { id: null, event: "message", data: [] };
  }

  push(chunk) {
    this.#pending += chunk;
    const records = [];
    let end = this.#pending.indexOf("\n");
    while (end !== -1) {
      const line = this.#pending.slice(0, end).replace(/\r$/, "");
      this.#pending = this.#pending.slice(end + 1);
      const record = this.#takeLine(line);
      if (record !== null) {
        records.push(record);
      }
      end = this.#pending.indexOf("\n");
    }
    return records;
  }

  #takeLine(line) {
    if (line === "") {
      const frame = this.#frame;
      this.#frame = SseParser.#emptyFrame();
      if (frame.data.length === 0) {
        return null;
      }
      return { id: frame.id, event: frame.event, data: frame.data.join("\n") };
    }
    if (line.startsWith(":")) {
      return null;
    }
    const colon = line.indexOf(":");
    const field = colon === -1 ? line : line.slice(0, colon);
    const value = colon === -1 ? "" : line.slice(colon + 1).replace(/^ /, "");
    if (field === "id") {
      this.#frame.id = value;
    } else if (field === "event") {
      this.#frame.event = value;
    } else if (field === "data") {
      this.#frame.data.push(value);
    }
    return null;
  }
}
