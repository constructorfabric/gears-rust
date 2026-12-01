import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, test } from "vitest";
import { App } from "./App.jsx";

const ignore = () => {};

describe("App", () => {
  test("the signed-in page shows the user, sign out, the form, her reports and the tenant count", () => {
    const view = {
      user: "alice",
      cards: [
        {
          report_id: "21000000-0000-4000-8000-000000000002",
          travel_cents: 2000,
          meals_cents: 300,
          total_cents: 2300,
          completed_at: "2026-12-03T10:01:00Z",
        },
        {
          report_id: "21000000-0000-4000-8000-000000000001",
          travel_cents: 1500,
          meals_cents: 700,
          total_cents: 2200,
          completed_at: "2026-12-03T09:30:00Z",
        },
      ],
      count: 3,
      notice: null,
    };

    expect(
      renderToStaticMarkup(
        <App view={view} onSubmit={ignore} onSignOut={ignore} />,
      ),
    ).toBe(
      [
        "<header>",
        "<h1>Expense reports</h1>",
        '<span class="user">alice</span>',
        '<button type="button">Sign out</button>',
        "</header>",
        "<main>",
        "<section>",
        "<h2>New report</h2>",
        "<form>",
        '<label>Travel (cents)<input type="number" min="1" max="1000000" step="1" required="" name="travel_cents"/></label>',
        '<label>Meals (cents)<input type="number" min="1" max="1000000" step="1" required="" name="meals_cents"/></label>',
        '<button type="submit">Submit</button>',
        "</form>",
        "</section>",
        "<section>",
        "<h2>My reports</h2>",
        '<ul class="cards">',
        "<li>",
        "<strong>2300 cents</strong>",
        "<span>travel 2000, meals 300</span>",
        '<time dateTime="2026-12-03T10:01:00Z">2026-12-03T10:01:00Z</time>',
        "</li>",
        "<li>",
        "<strong>2200 cents</strong>",
        "<span>travel 1500, meals 700</span>",
        '<time dateTime="2026-12-03T09:30:00Z">2026-12-03T09:30:00Z</time>',
        "</li>",
        "</ul>",
        "</section>",
        "<section>",
        "<h2>Tenant activity</h2>",
        "<p>3 reports completed</p>",
        "</section>",
        "</main>",
      ].join(""),
    );
  });
});
