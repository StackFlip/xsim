/* Clean-room discrete interval & interval_set compatibility shim for Dynarmic.
 * SPDX-License-Identifier: 0BSD
 */

#pragma once

#include <algorithm>
#include <map>
#include <utility>

namespace boost::icl {

template<typename T>
class discrete_interval {
public:
    discrete_interval() = default;
    discrete_interval(T lo, T hi)
        : lo_(lo), hi_(hi) {}

    static discrete_interval closed(T lo, T hi) {
        return discrete_interval(lo, hi);
    }

    T lower() const noexcept { return lo_; }
    T upper() const noexcept { return hi_; }
    bool empty() const noexcept { return lo_ > hi_; }

private:
    T lo_{};
    T hi_{};
};

template<typename T>
class interval_set {
public:
    class const_iterator {
    public:
        using map_iter = typename std::map<T, T>::const_iterator;
        explicit const_iterator(map_iter it)
            : it_(it) {}

        discrete_interval<T> operator*() const {
            return discrete_interval<T>::closed(it_->first, it_->second);
        }

        const_iterator& operator++() {
            ++it_;
            return *this;
        }

        bool operator!=(const const_iterator& other) const noexcept {
            return it_ != other.it_;
        }

        bool operator==(const const_iterator& other) const noexcept {
            return it_ == other.it_;
        }

    private:
        map_iter it_;
    };

    void add(const discrete_interval<T>& iv) {
        if (iv.empty()) {
            return;
        }
        T lo = iv.lower();
        T hi = iv.upper();

        auto it = intervals_.lower_bound(lo);
        if (it != intervals_.begin()) {
            auto prev = std::prev(it);
            if (prev->second >= lo || (lo > 0 && prev->second + 1 == lo)) {
                it = prev;
            }
        }
        while (it != intervals_.end()) {
            const bool touches = it->first <= hi || (it->first > 0 && it->first - 1 == hi);
            if (!touches) {
                break;
            }
            lo = std::min(lo, it->first);
            hi = std::max(hi, it->second);
            it = intervals_.erase(it);
        }
        intervals_.emplace(lo, hi);
    }

    void clear() noexcept { intervals_.clear(); }
    bool empty() const noexcept { return intervals_.empty(); }

    const_iterator begin() const noexcept { return const_iterator(intervals_.begin()); }
    const_iterator end() const noexcept { return const_iterator(intervals_.end()); }

private:
    std::map<T, T> intervals_;
};

}  // namespace boost::icl
