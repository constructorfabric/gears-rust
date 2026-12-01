// The signed-in page: the user and Sign out, the form, "My reports" and
// "Tenant activity". It renders the view `Page` hands out; text only, no raw
// HTML.
export function App({ view, onSubmit, onSignOut }) {
  const submit = (event) => {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    onSubmit(Number(form.get("travel_cents")), Number(form.get("meals_cents")));
  };

  return (
    <>
      <header>
        <h1>Expense reports</h1>
        <span className="user">{view.user}</span>
        <button type="button" onClick={onSignOut}>
          Sign out
        </button>
      </header>
      <main>
        <section>
          <h2>New report</h2>
          <form onSubmit={submit}>
            <label>
              Travel (cents)
              <input name="travel_cents" type="number" min="1" max="1000000" step="1" required />
            </label>
            <label>
              Meals (cents)
              <input name="meals_cents" type="number" min="1" max="1000000" step="1" required />
            </label>
            <button type="submit">Submit</button>
          </form>
          {view.notice !== null && <p>{view.notice}</p>}
        </section>
        <section>
          <h2>My reports</h2>
          <Cards cards={view.cards} />
        </section>
        <section>
          <h2>Tenant activity</h2>
          <p>{view.count === null ? "Loading" : `${view.count} reports completed`}</p>
        </section>
      </main>
    </>
  );
}

function Cards({ cards }) {
  if (cards === null) {
    return <p>Loading</p>;
  }
  if (cards.length === 0) {
    return <p>No reports yet</p>;
  }
  return (
    <ul className="cards">
      {cards.map((card) => (
        <li key={card.report_id}>
          <strong>{`${card.total_cents} cents`}</strong>
          <span>{`travel ${card.travel_cents}, meals ${card.meals_cents}`}</span>
          <time dateTime={card.completed_at}>{card.completed_at}</time>
        </li>
      ))}
    </ul>
  );
}
