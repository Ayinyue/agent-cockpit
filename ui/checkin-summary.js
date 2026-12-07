/* Pure home-page check-in summary; kept separate so the 10/11 wording has a regression test. */
(function (root) {
  function checkinSummary(items, placeholder) {
    const list = Array.isArray(items) ? items : [];
    const claimable = list.filter((x) => x && x.claimable === true && !x.error);
    const signed = list.filter((x) => x && x.signed_today === true);
    const unsigned = Math.max(0, list.length - signed.length);
    const allSigned = list.length > 0 && unsigned === 0;
    const description = placeholder
      ? '正在读状态'
      : claimable.length
        ? `${claimable.length} 家还能领`
        : allSigned
          ? '都领完了'
          : unsigned
            ? `还有 ${unsigned} 家今天未领`
            : '还没有签到项';
    return { claimable, signed, unsigned, allSigned, description };
  }
  root.checkinSummary = checkinSummary;
})(typeof window !== 'undefined' ? window : globalThis);
