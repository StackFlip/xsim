/* Clean-room interval_map compatibility shim for Dynarmic BlockRangeInformation.
 * SPDX-License-Identifier: 0BSD
 */

#pragma once

#include <boost/icl/interval_set.hpp>
#include <utility>
#include <vector>

namespace boost::icl {

template<typename K, typename V>
class interval_map {
public:
    using entry_type = std::pair<discrete_interval<K>, V>;
    using iterator = typename std::vector<entry_type>::iterator;
    using const_iterator = typename std::vector<entry_type>::const_iterator;

    void add(const entry_type& item) {
        if (item.first.empty()) {
            return;
        }
        entries_.push_back(item);
    }

    void clear() noexcept { entries_.clear(); }

    std::pair<const_iterator, const_iterator> equal_range(const discrete_interval<K>& query) const {
        matches_scratch_.clear();
        if (!query.empty()) {
            for (const auto& entry : entries_) {
                if (entry.first.upper() >= query.lower() && query.upper() >= entry.first.lower()) {
                    matches_scratch_.push_back(entry);
                }
            }
        }
        return {matches_scratch_.begin(), matches_scratch_.end()};
    }

private:
    std::vector<entry_type> entries_;
    mutable std::vector<entry_type> matches_scratch_;
};

}  // namespace boost::icl
