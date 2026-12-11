/* Clean-room Boost variant compatibility layer (C++20 std::variant-backed).
 * SPDX-License-Identifier: 0BSD
 */

#pragma once

#include <memory>
#include <type_traits>
#include <utility>
#include <variant>

namespace boost {

template<typename R = void>
struct static_visitor {
    using result_type = R;
};

template<typename T>
class recursive_wrapper {
public:
    using type = T;

    recursive_wrapper()
        : ptr_(std::make_unique<T>()) {}

    recursive_wrapper(const recursive_wrapper& other)
        : ptr_(std::make_unique<T>(*other.ptr_)) {}

    recursive_wrapper(recursive_wrapper&& other) noexcept = default;

    recursive_wrapper(const T& value)
        : ptr_(std::make_unique<T>(value)) {}

    recursive_wrapper(T&& value)
        : ptr_(std::make_unique<T>(std::move(value))) {}

    recursive_wrapper& operator=(const recursive_wrapper& other) {
        if (this != &other) {
            *ptr_ = *other.ptr_;
        }
        return *this;
    }

    recursive_wrapper& operator=(recursive_wrapper&& other) noexcept = default;

    recursive_wrapper& operator=(const T& value) {
        *ptr_ = value;
        return *this;
    }

    recursive_wrapper& operator=(T&& value) {
        *ptr_ = std::move(value);
        return *this;
    }

    T& get() { return *ptr_; }
    const T& get() const { return *ptr_; }

    T* get_pointer() { return ptr_.get(); }
    const T* get_pointer() const { return ptr_.get(); }

    operator T&() { return *ptr_; }
    operator const T&() const { return *ptr_; }

    T& operator*() { return *ptr_; }
    const T& operator*() const { return *ptr_; }

    T* operator->() { return ptr_.get(); }
    const T* operator->() const { return ptr_.get(); }

private:
    std::unique_ptr<T> ptr_;
};

template<typename T>
struct unwrap_recursive_type {
    using type = T;
};

template<typename T>
struct unwrap_recursive_type<recursive_wrapper<T>> {
    using type = T;
};

namespace detail {

template<typename T>
decltype(auto) unwrap_value(T& value) {
    return value;
}

template<typename T>
decltype(auto) unwrap_value(const T& value) {
    return value;
}

template<typename T>
decltype(auto) unwrap_value(T&& value) {
    return std::forward<T>(value);
}

template<typename T>
T& unwrap_value(recursive_wrapper<T>& wrapper) {
    return wrapper.get();
}

template<typename T>
const T& unwrap_value(const recursive_wrapper<T>& wrapper) {
    return wrapper.get();
}

template<typename T>
T&& unwrap_value(recursive_wrapper<T>&& wrapper) {
    return std::move(wrapper.get());
}

template<typename T, typename... Ts>
struct find_wrapped_type {
    static constexpr bool has_direct = (std::is_same_v<T, Ts> || ...);
    using type = std::conditional_t<has_direct, T, recursive_wrapper<T>>;
};

}  // namespace detail

template<typename... Ts>
class variant {
public:
    using storage_type = std::variant<Ts...>;

    variant() = default;
    variant(const variant&) = default;
    variant(variant&&) noexcept = default;
    variant& operator=(const variant&) = default;
    variant& operator=(variant&&) noexcept = default;

    template<
        typename U,
        typename DecayU = std::decay_t<U>,
        typename = std::enable_if_t<
            !std::is_same_v<DecayU, variant> &&
            (std::is_constructible_v<storage_type, U&&> ||
             std::is_constructible_v<storage_type, recursive_wrapper<DecayU>>)>>
    variant(U&& value)
        : storage_(make_storage(std::forward<U>(value))) {}

    int which() const noexcept { return static_cast<int>(storage_.index()); }

    storage_type& raw() noexcept { return storage_; }
    const storage_type& raw() const noexcept { return storage_; }

private:
    template<typename U>
    static storage_type make_storage(U&& value) {
        using DecayU = std::decay_t<U>;
        if constexpr (std::is_constructible_v<storage_type, U&&>) {
            return storage_type(std::forward<U>(value));
        } else {
            return storage_type(recursive_wrapper<DecayU>(std::forward<U>(value)));
        }
    }

    storage_type storage_;
};

template<typename Visitor, typename... Ts>
decltype(auto) apply_visitor(Visitor&& visitor, variant<Ts...>& v) {
    return std::visit(
        [&visitor](auto& alt) -> decltype(auto) {
            return visitor(detail::unwrap_value(alt));
        },
        v.raw());
}

template<typename Visitor, typename... Ts>
decltype(auto) apply_visitor(Visitor&& visitor, const variant<Ts...>& v) {
    return std::visit(
        [&visitor](const auto& alt) -> decltype(auto) {
            return visitor(detail::unwrap_value(alt));
        },
        v.raw());
}

template<typename Visitor, typename... Ts>
decltype(auto) apply_visitor(Visitor&& visitor, variant<Ts...>&& v) {
    return std::visit(
        [&visitor](auto&& alt) -> decltype(auto) {
            return visitor(detail::unwrap_value(std::move(alt)));
        },
        std::move(v).raw());
}

template<typename T, typename... Ts>
T* get(variant<Ts...>* v) noexcept {
    if (!v) {
        return nullptr;
    }
    using Stored = typename detail::find_wrapped_type<std::remove_cv_t<T>, Ts...>::type;
    if constexpr (std::is_same_v<Stored, std::remove_cv_t<T>>) {
        return std::get_if<Stored>(&v->raw());
    } else {
        auto* wrapped = std::get_if<Stored>(&v->raw());
        return wrapped ? wrapped->get_pointer() : nullptr;
    }
}

template<typename T, typename... Ts>
const T* get(const variant<Ts...>* v) noexcept {
    if (!v) {
        return nullptr;
    }
    using Stored = typename detail::find_wrapped_type<std::remove_cv_t<T>, Ts...>::type;
    if constexpr (std::is_same_v<Stored, std::remove_cv_t<T>>) {
        return std::get_if<Stored>(&v->raw());
    } else {
        const auto* wrapped = std::get_if<Stored>(&v->raw());
        return wrapped ? wrapped->get_pointer() : nullptr;
    }
}

template<typename T, typename... Ts>
T& get(variant<Ts...>& v) {
    auto* ptr = get<T>(&v);
    if (!ptr) {
        throw std::bad_variant_access();
    }
    return *ptr;
}

template<typename T, typename... Ts>
const T& get(const variant<Ts...>& v) {
    const auto* ptr = get<T>(&v);
    if (!ptr) {
        throw std::bad_variant_access();
    }
    return *ptr;
}

}  // namespace boost
