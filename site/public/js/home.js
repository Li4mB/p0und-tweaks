// The home page shows the newest reviews, if there are any.
(function () {
  "use strict";
  var box = document.getElementById("home-reviews");
  if (!box || !window.p0und) return;

  fetch("/api/reviews", { headers: { Accept: "application/json" } })
    .then(function (response) {
      return response.ok ? response.json() : null;
    })
    .then(function (board) {
      if (!board) return;
      box.textContent = "";
      if (board.count === 0) {
        box.appendChild(window.p0und.el("p", "dim", "No reviews yet. Yours could be the first."));
        return;
      }
      box.appendChild(window.p0und.summaryLine(board));
      board.reviews.slice(0, 3).forEach(function (review) {
        box.appendChild(window.p0und.reviewCard(review));
      });
    })
    .catch(function () {
      /* The link under the box still leads to the board. */
    });
})();
