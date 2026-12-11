// Shared by the pages that show reviews. Everything a visitor wrote is put
// on the page as text, never as markup.
(function () {
  "use strict";

  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  /** Five squares, `rating` of them filled. */
  function stars(rating) {
    var whole = Math.max(0, Math.min(5, Math.round(rating)));
    var box = el("span", "stars");
    box.setAttribute("role", "img");
    box.setAttribute("aria-label", whole + " out of 5");
    for (var i = 1; i <= 5; i++) {
      box.appendChild(el("i", i <= whole ? "" : "off"));
    }
    return box;
  }

  /** One review as a card. */
  function reviewCard(review) {
    var card = el("article", "review");
    var head = el("header");
    head.appendChild(stars(review.rating));
    head.appendChild(el("span", "who", review.name));
    var when = review.date || (review.created_at || "").slice(0, 10);
    if (when) head.appendChild(el("span", "when", when));
    card.appendChild(head);
    card.appendChild(el("p", "words", review.body));
    return card;
  }

  /** "4.5 out of 5 from 12 reviews", with its squares. */
  function summaryLine(board) {
    var line = el("div", "summary-line");
    line.appendChild(el("span", "big-number", String(board.average)));
    line.appendChild(stars(board.average));
    var many = board.count === 1 ? "1 review" : board.count + " reviews";
    line.appendChild(el("span", "dim", "out of 5, from " + many));
    return line;
  }

  window.p0und = { el: el, stars: stars, reviewCard: reviewCard, summaryLine: summaryLine };
})();
